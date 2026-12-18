//! Writes `Host` blocks back to an SSH configuration file.
//!
//! The parser flattens hosts (wildcards applied, duplicates merged, comments
//! dropped), so writing parsed hosts back would lose information. The writer
//! instead edits the raw text: it only touches the lines it manages and keeps
//! everything else, comments included, as it was.

use anyhow::{bail, Context, Result};
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::parser::{parse_line, parse_patterns, strip_comment};
use super::{EntryType, Parser, SourceSpan};

const DEFAULT_INDENT: &str = "    ";

/// The settings of a `Host` block that the writer manages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostFields {
    pub patterns: Vec<String>,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<String>,
}

impl HostFields {
    /// The managed keywords, in the order they are written, with their values.
    fn settings(&self) -> [(&'static str, Option<&str>); 3] {
        [
            ("HostName", self.hostname.as_deref()),
            ("User", self.user.as_deref()),
            ("Port", self.port.as_deref()),
        ]
    }

    /// Checks that the fields can be written as valid `ssh_config` lines.
    ///
    /// # Errors
    ///
    /// Will return `Err` describing the first field that cannot be written.
    pub fn check_writable(&self) -> Result<()> {
        if self.patterns.is_empty() {
            bail!("Host needs at least one name");
        }

        let values = self
            .patterns
            .iter()
            .map(|p| ("Host", Some(p.as_str())))
            .chain(self.settings());

        for (key, value) in values {
            let Some(value) = value else { continue };
            if value.trim().is_empty() {
                bail!("{key} cannot be blank");
            }
            // ssh_config has no escape for quotes, and a value cannot span lines.
            if value.contains(['"', '\n', '\r']) {
                bail!("{key} cannot contain quotes or line breaks");
            }
        }

        Ok(())
    }
}

/// A `Host` block as written in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The settings of the block itself, without those it inherits from
    /// `Host *` or global lines.
    pub fields: HostFields,
    /// The raw lines of the block, to detect that the file changed before
    /// writing over it.
    pub text: String,
}

const FILE_CHANGED: &str =
    "The configuration file changed since it was loaded, reload it with ctrl+r";

/// The raw text of lines `start..=end` (1-based), if the file has them.
fn block_text(content: &str, start: usize, end: usize) -> Option<String> {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    (start > 0 && start <= end && end <= lines.len()).then(|| lines[start - 1..end].concat())
}

/// Reads the block on lines `start..=end` (1-based) of `content`.
///
/// # Errors
///
/// Will return `Err` if those lines are not a `Host` block.
pub fn parse_block(content: &str, start: usize, end: usize) -> Result<Block> {
    let text = block_text(content, start, end).context(FILE_CHANGED)?;

    let mut lines = text
        .lines()
        .map(|line| strip_comment(line).trim())
        .filter(|line| !line.is_empty());

    let (key, value) = lines
        .next()
        .and_then(|line| parse_line(line).ok())
        .context(FILE_CHANGED)?;
    if key != EntryType::Host {
        bail!(FILE_CHANGED);
    }

    let mut fields = HostFields {
        patterns: parse_patterns(&value),
        ..HostFields::default()
    };

    // The first value of a keyword is the one ssh uses, and the one
    // `replace_block` keeps.
    for (key, value) in lines.filter_map(|line| parse_line(line).ok()) {
        let slot = match key {
            EntryType::Hostname => &mut fields.hostname,
            EntryType::User => &mut fields.user,
            EntryType::Port => &mut fields.port,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(value);
        }
    }

    Ok(Block { fields, text })
}

/// Reads the block at `span` from its file.
///
/// # Errors
///
/// Will return `Err` if the file cannot be read or `span` is not a `Host`
/// block in it.
pub fn read_block(span: &SourceSpan) -> Result<Block> {
    let content = fs::read_to_string(&span.file)
        .with_context(|| format!("Cannot read {}", span.file.display()))?;
    parse_block(&content, span.start, span.end)
}

/// Quotes a value when it would otherwise be split or cut by a comment.
fn format_value(value: &str) -> String {
    if value.contains(char::is_whitespace) || value.contains('#') {
        format!("\"{value}\"")
    } else {
        value.to_string()
    }
}

/// The keyword of a configuration line, if it has one.
fn line_keyword(line: &str) -> Option<&str> {
    strip_comment(line)
        .trim()
        .split([' ', '\t', '='])
        .next()
        .filter(|key| !key.is_empty())
}

fn leading_whitespace(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// The line ending used by the file, so added lines match it.
fn line_ending(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// The indentation of the first indented setting in `lines`, if any.
fn detect_indent<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<String> {
    lines
        .into_iter()
        .filter(|line| line_keyword(line).is_some())
        .map(leading_whitespace)
        .find(|indent| !indent.is_empty())
        .map(str::to_string)
}

/// The text of a new block, without a trailing blank line.
fn render_block(fields: &HostFields, indent: &str, eol: &str) -> String {
    let patterns = fields
        .patterns
        .iter()
        .map(|p| format_value(p))
        .collect::<Vec<_>>()
        .join(" ");

    let mut block = format!("Host {patterns}{eol}");
    for (key, value) in fields.settings() {
        if let Some(value) = value {
            let _ = write!(block, "{indent}{key} {}{eol}", format_value(value));
        }
    }

    block
}

/// Returns `content` with a new block for `fields` at its end.
#[must_use]
pub fn append_block(content: &str, fields: &HostFields) -> String {
    let eol = line_ending(content);
    let indent = detect_indent(content.lines()).unwrap_or_else(|| DEFAULT_INDENT.to_string());

    let mut result = content.to_string();
    if !result.is_empty() {
        if !result.ends_with('\n') {
            result.push_str(eol);
        }
        if !result.ends_with(&format!("{eol}{eol}")) && result.trim() != "" {
            result.push_str(eol);
        }
    }

    result.push_str(&render_block(fields, &indent, eol));
    result
}

/// Returns `content` with the block on lines `start..=end` (1-based) set to
/// `fields`. Managed keywords are changed in place, added when missing and
/// removed when their value is `None`. Every other line is kept.
///
/// # Errors
///
/// Will return `Err` if line `start` is not a `Host` line, which means the
/// file changed since it was read.
pub fn replace_block(
    content: &str,
    start: usize,
    end: usize,
    fields: &HostFields,
) -> Result<String> {
    let eol = line_ending(content);
    let lines: Vec<&str> = content.split_inclusive('\n').collect();

    if start == 0 || start > end || end > lines.len() {
        bail!(FILE_CHANGED);
    }

    let block = &lines[start - 1..end];
    let host_line = block[0];
    if !line_keyword(host_line).is_some_and(|key| key.eq_ignore_ascii_case("host")) {
        bail!(FILE_CHANGED);
    }

    let indent = detect_indent(block[1..].iter().copied())
        .or_else(|| detect_indent(lines.iter().copied()))
        .unwrap_or_else(|| DEFAULT_INDENT.to_string());

    let patterns = fields
        .patterns
        .iter()
        .map(|p| format_value(p))
        .collect::<Vec<_>>()
        .join(" ");
    let mut new_block = vec![rewrite_line(host_line, &patterns, eol)];

    let settings = fields.settings();
    let mut written = [false; 3];

    for line in &block[1..] {
        let managed = line_keyword(line).and_then(|key| {
            settings
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case(key))
        });

        match managed {
            None => new_block.push((*line).to_string()),
            // A repeated keyword is dropped: the form shows a single value.
            Some(i) if written[i] => {}
            Some(i) => {
                written[i] = true;
                if let Some(value) = settings[i].1 {
                    new_block.push(rewrite_line(line, &format_value(value), eol));
                }
            }
        }
    }

    // Missing settings go after the last setting of the block.
    let insert_at = new_block
        .iter()
        .rposition(|line| line_keyword(line).is_some())
        .map_or(new_block.len(), |i| i + 1);
    let missing: Vec<String> = settings
        .iter()
        .zip(written)
        .filter(|(_, written)| !written)
        .filter_map(|((key, value), _)| {
            value.map(|v| format!("{indent}{key} {}{eol}", format_value(v)))
        })
        .collect();
    if insert_at > 0 && !new_block[insert_at - 1].ends_with('\n') {
        new_block[insert_at - 1].push_str(eol);
    }
    new_block.splice(insert_at..insert_at, missing);

    let mut result: String = lines[..start - 1].concat();
    result.push_str(&new_block.concat());
    result.push_str(&lines[end..].concat());

    Ok(result)
}

/// Replaces the value of a configuration line, keeping its indentation,
/// keyword spelling, trailing comment and line ending.
fn rewrite_line(line: &str, value: &str, eol: &str) -> String {
    let indent = leading_whitespace(line);
    let keyword = line_keyword(line).unwrap_or_default();

    let without_eol = line.trim_end_matches(['\n', '\r']);
    let code = strip_comment(without_eol);
    let comment = &without_eol[code.len()..];
    let comment = if comment.is_empty() {
        String::new()
    } else {
        format!(" {}", comment.trim())
    };

    let ending = if line.ends_with('\n') { eol } else { "" };
    format!("{indent}{keyword} {value}{comment}{ending}")
}

/// Adds a `Host` block at the end of `file`, creating the file if needed.
///
/// # Errors
///
/// Will return `Err` if the fields cannot be written, or the file cannot be
/// read or written.
pub fn append_host(file: &Path, fields: &HostFields) -> Result<()> {
    fields.check_writable()?;

    let content = match fs::read_to_string(file) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("Cannot read {}", file.display())),
    };

    write_config(file, &append_block(&content, fields))
}

/// Sets the block at `span` to `fields`, if the block still reads
/// `expected_text` (the [`Block::text`] read before editing it).
///
/// # Errors
///
/// Will return `Err` if the fields cannot be written, the file changed since
/// the block was read, or the file cannot be read or written.
pub fn replace_host(span: &SourceSpan, expected_text: &str, fields: &HostFields) -> Result<()> {
    fields.check_writable()?;

    let content = fs::read_to_string(&span.file)
        .with_context(|| format!("Cannot read {}", span.file.display()))?;

    if block_text(&content, span.start, span.end).as_deref() != Some(expected_text) {
        bail!(FILE_CHANGED);
    }

    write_config(
        &span.file,
        &replace_block(&content, span.start, span.end, fields)?,
    )
}

/// The path of the copy kept of a file before sshs changes it.
#[must_use]
pub fn backup_path(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".sshs.bak");
    file.with_file_name(name)
}

/// Writes `content` to `file` if it parses: the previous version is copied
/// to [`backup_path`], and the new one is written to a temporary file and
/// renamed over the old one, so the file is never left half-written.
fn write_config(file: &Path, content: &str) -> Result<()> {
    Parser::new()
        .parse(&mut content.as_bytes())
        .map_err(|err| anyhow::anyhow!("The change would make the file unreadable: {err:?}"))?;

    let existing = fs::metadata(file).ok();
    if existing.is_some() {
        fs::copy(file, backup_path(file))
            .with_context(|| format!("Cannot back up {}", file.display()))?;
    }

    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file.file_name().unwrap_or_default());
    tmp_name.push(".sshs.tmp");
    let tmp = file.with_file_name(tmp_name);

    let result = (|| -> std::io::Result<()> {
        let mut out = fs::File::create(&tmp)?;
        match &existing {
            Some(metadata) => out.set_permissions(metadata.permissions())?,
            None => set_private(&out)?,
        }
        out.write_all(content.as_bytes())?;
        out.sync_all()?;
        fs::rename(&tmp, file)
    })();

    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("Cannot write {}", file.display()))
}

#[cfg(unix)]
fn set_private(file: &fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private(_file: &fs::File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(
        patterns: &[&str],
        hostname: Option<&str>,
        user: Option<&str>,
        port: Option<&str>,
    ) -> HostFields {
        HostFields {
            patterns: patterns.iter().map(|p| (*p).to_string()).collect(),
            hostname: hostname.map(str::to_string),
            user: user.map(str::to_string),
            port: port.map(str::to_string),
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sshs_{}_writer_{name}", std::process::id()))
    }

    #[test]
    fn test_append_to_empty_content() {
        let result = append_block(
            "",
            &fields(&["web"], Some("10.0.0.1"), Some("me"), Some("2222")),
        );
        assert_eq!(
            result,
            "Host web\n    HostName 10.0.0.1\n    User me\n    Port 2222\n"
        );
    }

    #[test]
    fn test_append_matches_indent_and_separates_blocks() {
        let content = "Host a\n  User x";
        let result = append_block(content, &fields(&["b", "b2"], None, Some("y"), None));
        assert_eq!(result, "Host a\n  User x\n\nHost b b2\n  User y\n");
    }

    #[test]
    fn test_append_keeps_crlf_line_endings() {
        let result = append_block(
            "Host a\r\n\tUser x\r\n",
            &fields(&["b"], None, Some("y"), None),
        );
        assert_eq!(result, "Host a\r\n\tUser x\r\n\r\nHost b\r\n\tUser y\r\n");
    }

    #[test]
    fn test_append_quotes_values_with_spaces() {
        let result = append_block("", &fields(&["b"], None, Some("john doe"), None));
        assert_eq!(result, "Host b\n    User \"john doe\"\n");
    }

    #[test]
    fn test_replace_keeps_comments_and_unmanaged_lines() {
        let content = concat!(
            "Host *\n  User def\n\n",
            "Host a old # main box\n  # the box\n  hostname=1.1.1.1\n",
            "  ForwardAgent yes\n  Port 22 # ssh\n\n# next\nHost z\n",
        );
        let new_fields = fields(&["a", "b"], Some("2.2.2.2"), Some("me"), Some("2200"));
        let result = replace_block(content, 4, 8, &new_fields).unwrap();
        assert_eq!(
            result,
            concat!(
                "Host *\n  User def\n\n",
                "Host a b # main box\n  # the box\n  hostname 2.2.2.2\n",
                "  ForwardAgent yes\n  Port 2200 # ssh\n  User me\n\n# next\nHost z\n",
            )
        );
    }

    #[test]
    fn test_replace_removes_cleared_and_repeated_settings() {
        let content = "Host a\n  User x\n  Port 1\n  Port 2\n";
        let result = replace_block(content, 1, 4, &fields(&["a"], None, None, Some("3"))).unwrap();
        assert_eq!(result, "Host a\n  Port 3\n");
    }

    #[test]
    fn test_replace_block_without_trailing_newline() {
        let result = replace_block("Host a", 1, 1, &fields(&["a"], None, Some("x"), None)).unwrap();
        assert_eq!(result, "Host a\n    User x\n");
    }

    #[test]
    fn test_replace_refuses_when_file_changed() {
        let content = "# comment\nHost a\n";
        assert!(replace_block(content, 1, 2, &fields(&["a"], None, None, None)).is_err());
        assert!(replace_block(content, 2, 5, &fields(&["a"], None, None, None)).is_err());
    }

    #[test]
    fn test_parse_block_reads_own_settings_only() {
        let content = concat!(
            "User global\n",
            "Host \"my lab\" lab2 # comment\n",
            "  # HostName commented\n",
            "  Port=2200\n",
            "  Port 2300\n",
            "  hostname \"10.0.0.1\"\n",
            "  ForwardAgent yes\n",
        );
        let block = parse_block(content, 2, 7).unwrap();

        assert_eq!(
            block.fields,
            fields(&["my lab", "lab2"], Some("10.0.0.1"), None, Some("2200"))
        );
        assert!(block.text.starts_with("Host \"my lab\""));
        assert!(block.text.ends_with("ForwardAgent yes\n"));

        assert!(parse_block(content, 1, 2).is_err(), "not a Host line");
        assert!(parse_block(content, 2, 9).is_err(), "past the end");
    }

    #[test]
    fn test_replace_host_refuses_when_block_changed() {
        let path = temp_path("stale.conf");
        fs::write(&path, "Host a\n  User x\n").unwrap();

        let span = SourceSpan {
            file: path.clone(),
            start: 1,
            end: 2,
        };
        let block = read_block(&span).unwrap();

        // Someone else changes the block after it was read.
        fs::write(&path, "Host a\n  User changed\n").unwrap();
        let result = replace_host(&span, &block.text, &fields(&["a"], None, Some("z"), None));
        let content = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).ok();

        assert!(result.unwrap_err().to_string().contains("changed"));
        assert_eq!(content, "Host a\n  User changed\n");
    }

    #[test]
    fn test_check_writable_rejects_quotes_and_blank_values() {
        assert!(fields(&[], None, None, None).check_writable().is_err());
        assert!(fields(&["a"], None, Some("x\"y"), None)
            .check_writable()
            .is_err());
        assert!(fields(&["a"], Some(" "), None, None)
            .check_writable()
            .is_err());
        assert!(fields(&["a"], Some("h"), Some("u"), Some("22"))
            .check_writable()
            .is_ok());
    }

    #[test]
    fn test_append_host_writes_file_and_backup_and_parses_back() {
        let path = temp_path("append.conf");
        fs::write(&path, "Host a\n  User x\n").unwrap();

        append_host(
            &path,
            &fields(&["b"], Some("b.example.com"), None, Some("2022")),
        )
        .unwrap();

        let backup = backup_path(&path);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "Host a\n  User x\n");

        let hosts = Parser::new().parse_file(&path).unwrap();
        fs::remove_file(&path).ok();
        fs::remove_file(&backup).ok();

        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[1].get_patterns(), &vec!["b".to_string()]);
        assert_eq!(
            hosts[1].get(&super::super::EntryType::Port).as_deref(),
            Some("2022")
        );
    }

    #[test]
    fn test_append_host_creates_private_file() {
        let path = temp_path("new.conf");
        fs::remove_file(&path).ok();

        append_host(&path, &fields(&["a"], None, None, None)).unwrap();
        let content = fs::read_to_string(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_file(&path).ok();

        assert_eq!(content, "Host a\n");
        assert!(!backup_path(&path).exists());
    }

    #[test]
    fn test_replace_host_uses_parsed_span() {
        let path = temp_path("replace.conf");
        fs::write(&path, "# top\nHost a\n  User x\n\nHost b\n  User y\n").unwrap();

        let hosts = Parser::new().parse_file(&path).unwrap();
        let span = hosts[1].source().unwrap().clone();
        let block = read_block(&span).unwrap();
        assert_eq!(block.fields, fields(&["b"], None, Some("y"), None));
        replace_host(&span, &block.text, &fields(&["b"], None, Some("z"), None)).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).ok();
        fs::remove_file(backup_path(&path)).ok();

        assert_eq!(content, "# top\nHost a\n  User x\n\nHost b\n  User z\n");
    }
}
