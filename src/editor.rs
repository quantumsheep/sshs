use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::process::{Command, ExitStatus};

#[cfg(windows)]
const DEFAULT_EDITOR: &str = "notepad";
#[cfg(not(windows))]
const DEFAULT_EDITOR: &str = "vi";

#[derive(Debug, PartialEq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Picks the editor from the values of `$VISUAL` and `$EDITOR`, falling back
/// to the platform default when both are unset or blank.
///
/// # Errors
///
/// Will return `Err` if the chosen value cannot be split into a command.
pub fn resolve(visual: Option<&str>, editor: Option<&str>) -> Result<EditorCommand> {
    let value = [visual, editor]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or(DEFAULT_EDITOR);

    if Path::new(value).is_file() {
        return Ok(EditorCommand {
            program: value.to_string(),
            args: Vec::new(),
        });
    }

    let mut words = split_command_line(value)
        .ok_or_else(|| anyhow!("Unbalanced quotes in editor command: {value}"))?
        .into_iter();
    let program = words
        .next()
        .ok_or_else(|| anyhow!("Editor command is empty: {value}"))?;

    Ok(EditorCommand {
        program,
        args: words.collect(),
    })
}

/// # Errors
///
/// Will return `Err` if the configured editor cannot be split into a command.
pub fn from_env() -> Result<EditorCommand> {
    resolve(
        std::env::var("VISUAL").ok().as_deref(),
        std::env::var("EDITOR").ok().as_deref(),
    )
}

impl EditorCommand {
    /// Opens `path` in the editor and waits for it to exit.
    ///
    /// # Errors
    ///
    /// Will return `Err` if the editor cannot be launched.
    pub fn edit(&self, path: &Path) -> Result<ExitStatus> {
        #[cfg(windows)]
        let program = windows::locate(&self.program);
        #[cfg(not(windows))]
        let program = &self.program;

        Command::new(program)
            .args(&self.args)
            .arg(path)
            .status()
            .with_context(|| {
                format!(
                    "Failed to launch editor: {}\nSet $VISUAL or $EDITOR to the editor you want to use.",
                    self.program
                )
            })
    }
}

#[cfg(not(windows))]
fn split_command_line(value: &str) -> Option<Vec<String>> {
    shlex::split(value)
}

#[cfg(windows)]
use windows::split_command_line;

#[cfg(windows)]
mod windows {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    /// Splits on whitespace outside double quotes. Backslashes stay literal
    /// because they are path separators here, which rules out `shlex`.
    ///
    /// Returns `None` when a quote is left open.
    pub fn split_command_line(value: &str) -> Option<Vec<String>> {
        let mut words = Vec::new();
        let mut word: Option<String> = None;
        let mut in_quotes = false;

        for c in value.chars() {
            if c == '"' {
                in_quotes = !in_quotes;
                word.get_or_insert_default();
            } else if c.is_whitespace() && !in_quotes {
                words.extend(word.take());
            } else {
                word.get_or_insert_default().push(c);
            }
        }
        words.extend(word);

        (!in_quotes).then_some(words)
    }

    /// `CreateProcess` only appends `.exe` to a bare name, so launchers such as
    /// `code.cmd` have to be looked up in `PATH` with the `PATHEXT` extensions.
    pub fn locate(program: &str) -> PathBuf {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let extensions =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());

        find_in_path(program, &path, &extensions).unwrap_or_else(|| program.into())
    }

    pub fn find_in_path(program: &str, path: &OsStr, extensions: &str) -> Option<PathBuf> {
        let is_bare_name =
            !program.contains(['/', '\\', ':']) && Path::new(program).extension().is_none();
        if !is_bare_name {
            return None;
        }

        std::env::split_paths(path)
            .flat_map(|dir| {
                extensions
                    .split(';')
                    .filter(|extension| !extension.is_empty())
                    .map(move |extension| dir.join(format!("{program}{extension}")))
            })
            .find(|candidate| candidate.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn command(program: &str, args: &[&str]) -> EditorCommand {
        EditorCommand {
            program: program.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn test_visual_takes_precedence_over_editor() {
        assert_eq!(
            resolve(Some("emacs"), Some("nano")).unwrap(),
            command("emacs", &[])
        );
    }

    #[test]
    fn test_blank_values_are_skipped() {
        assert_eq!(
            resolve(Some(""), Some("nano")).unwrap(),
            command("nano", &[])
        );
        assert_eq!(
            resolve(Some("  \t"), Some(" nano ")).unwrap(),
            command("nano", &[])
        );
    }

    #[test]
    fn test_platform_default_applies_without_a_configured_editor() {
        let expected = if cfg!(windows) { "notepad" } else { "vi" };

        assert_eq!(resolve(None, None).unwrap(), command(expected, &[]));
        assert_eq!(
            resolve(Some(" "), Some("")).unwrap(),
            command(expected, &[])
        );
    }

    #[test]
    fn test_arguments_are_split() {
        assert_eq!(
            resolve(None, Some("code  --wait --new-window")).unwrap(),
            command("code", &["--wait", "--new-window"])
        );
    }

    #[test]
    fn test_quoted_program_with_spaces_is_one_word() {
        assert_eq!(
            resolve(None, Some(r#""/opt/my editor/bin/edit" --wait"#)).unwrap(),
            command("/opt/my editor/bin/edit", &["--wait"])
        );
    }

    #[test]
    fn test_unbalanced_quotes_are_rejected() {
        assert!(resolve(None, Some(r#""code --wait"#)).is_err());
    }

    #[test]
    fn test_unquoted_path_to_an_existing_file_is_the_program() {
        let dir = TempDir::new("editor path with spaces");
        let program = dir.path().join("my editor.exe");
        std::fs::write(&program, "").unwrap();
        let program = program.to_str().unwrap();

        assert_eq!(resolve(None, Some(program)).unwrap(), command(program, &[]));
    }

    #[test]
    fn test_launch_failure_gives_actionable_error() {
        let message = command("sshs-no-such-editor", &[])
            .edit(Path::new("config"))
            .unwrap_err()
            .to_string();

        assert!(message.contains("sshs-no-such-editor"), "{message}");
        assert!(message.contains("$VISUAL"), "{message}");
        assert!(message.contains("$EDITOR"), "{message}");
    }

    #[cfg(windows)]
    #[test]
    fn test_backslash_paths_survive_splitting() {
        assert_eq!(
            resolve(None, Some(r"C:\tools\new\vim.exe -n")).unwrap(),
            command(r"C:\tools\new\vim.exe", &["-n"])
        );
        assert_eq!(
            resolve(None, Some(r#""C:\No Such Dir\edit.exe" -n"#)).unwrap(),
            command(r"C:\No Such Dir\edit.exe", &["-n"])
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_bare_name_finds_cmd_launcher_in_path() {
        let empty = TempDir::new("path_empty");
        let bin = TempDir::new("path_bin");
        let launcher = bin.path().join("code.cmd");
        std::fs::write(&launcher, "").unwrap();
        // VS Code ships a `code` shell script next to `code.cmd`, which
        // Windows cannot execute.
        std::fs::write(bin.path().join("code"), "").unwrap();

        let path = std::env::join_paths([empty.path(), bin.path()]).unwrap();
        let find = |program| windows::find_in_path(program, &path, ".exe;.cmd");

        assert_eq!(find("code"), Some(launcher));
        assert_eq!(find("missing"), None);
    }
}
