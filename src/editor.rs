use anyhow::{anyhow, Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

#[cfg(windows)]
const DEFAULT_EDITOR: &str = "notepad";
#[cfg(not(windows))]
const DEFAULT_EDITOR: &str = "vi";

#[derive(Clone, Debug, PartialEq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditorChoice {
    pub label: String,
    pub command: EditorCommand,
}

struct KnownEditor {
    label: &'static str,
    program: &'static str,
    args: &'static [&'static str],
}

const KNOWN_EDITORS: [KnownEditor; 4] = [
    KnownEditor {
        label: "VS Code",
        program: "code",
        args: &["--wait"],
    },
    BUILT_IN_EDITOR,
    KnownEditor {
        label: "Vim",
        program: "vim",
        args: &[],
    },
    KnownEditor {
        label: "Neovim",
        program: "nvim",
        args: &[],
    },
];

#[cfg(windows)]
const BUILT_IN_EDITOR: KnownEditor = KnownEditor {
    label: "Notepad",
    program: "notepad",
    args: &[],
};
#[cfg(target_os = "macos")]
const BUILT_IN_EDITOR: KnownEditor = KnownEditor {
    label: "TextEdit (system default)",
    program: "open",
    args: &["-W", "-t"],
};
#[cfg(not(any(windows, target_os = "macos")))]
const BUILT_IN_EDITOR: KnownEditor = KnownEditor {
    label: "nano",
    program: "nano",
    args: &[],
};

/// Lists the editors to offer: the one configured in `$VISUAL` or `$EDITOR`,
/// then the known editors for which `is_available` holds. The list is never
/// empty, it falls back to the platform default.
///
/// # Errors
///
/// Will return `Err` if the configured editor cannot be split into a command.
pub fn choices(
    visual: Option<&str>,
    editor: Option<&str>,
    is_available: &dyn Fn(&str) -> bool,
) -> Result<Vec<EditorChoice>> {
    let configured = [("$VISUAL", visual), ("$EDITOR", editor)]
        .into_iter()
        .filter_map(|(variable, value)| Some((variable, value?.trim())))
        .find(|(_, value)| !value.is_empty());

    let mut choices = Vec::new();
    if let Some((variable, value)) = configured {
        choices.push(EditorChoice {
            label: format!("{variable}: {value}"),
            command: parse_command(value)?,
        });
    }

    let configured_program = choices.first().map(|choice| choice.command.program.clone());
    choices.extend(
        KNOWN_EDITORS
            .iter()
            .filter(|known| configured_program.as_deref() != Some(known.program))
            .filter(|known| is_available(known.program))
            .map(|known| EditorChoice {
                label: known.label.to_string(),
                command: EditorCommand {
                    program: known.program.to_string(),
                    args: known.args.iter().map(ToString::to_string).collect(),
                },
            }),
    );

    if choices.is_empty() {
        choices.push(EditorChoice {
            label: DEFAULT_EDITOR.to_string(),
            command: EditorCommand {
                program: DEFAULT_EDITOR.to_string(),
                args: Vec::new(),
            },
        });
    }

    Ok(choices)
}

/// # Errors
///
/// Will return `Err` if the configured editor cannot be split into a command.
pub fn choices_from_env() -> Result<Vec<EditorChoice>> {
    choices(
        std::env::var("VISUAL").ok().as_deref(),
        std::env::var("EDITOR").ok().as_deref(),
        &|program| search_path(program).is_some(),
    )
}

fn parse_command(value: &str) -> Result<EditorCommand> {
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

/// Looks `program`, a bare name, up in `PATH`.
fn search_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();

    find_in_path(program, &path, &executable_extensions())
}

fn find_in_path(program: &str, path: &OsStr, extensions: &[String]) -> Option<PathBuf> {
    std::env::split_paths(path)
        .flat_map(|dir| {
            extensions
                .iter()
                .map(move |extension| dir.join(format!("{program}{extension}")))
        })
        .find(|candidate| candidate.is_file())
}

#[cfg(not(windows))]
fn executable_extensions() -> Vec<String> {
    vec![String::new()]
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
use windows::{executable_extensions, split_command_line};

#[cfg(windows)]
mod windows {
    use super::search_path;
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
        let is_bare_name =
            !program.contains(['/', '\\', ':']) && Path::new(program).extension().is_none();

        is_bare_name
            .then(|| search_path(program))
            .flatten()
            .unwrap_or_else(|| program.into())
    }

    pub fn executable_extensions() -> Vec<String> {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(ToString::to_string)
            .collect()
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

    fn choice(label: &str, program: &str, args: &[&str]) -> EditorChoice {
        EditorChoice {
            label: label.to_string(),
            command: command(program, args),
        }
    }

    fn built_in_choice() -> EditorChoice {
        if cfg!(windows) {
            choice("Notepad", "notepad", &[])
        } else if cfg!(target_os = "macos") {
            choice("TextEdit (system default)", "open", &["-W", "-t"])
        } else {
            choice("nano", "nano", &[])
        }
    }

    #[test]
    fn test_known_editors_are_listed_in_order() {
        assert_eq!(
            choices(None, None, &|_| true).unwrap(),
            [
                choice("VS Code", "code", &["--wait"]),
                built_in_choice(),
                choice("Vim", "vim", &[]),
                choice("Neovim", "nvim", &[]),
            ]
        );
    }

    #[test]
    fn test_unavailable_editors_are_left_out() {
        assert_eq!(
            choices(None, None, &|program| ["code", "nvim"].contains(&program)).unwrap(),
            [
                choice("VS Code", "code", &["--wait"]),
                choice("Neovim", "nvim", &[]),
            ]
        );
    }

    #[test]
    fn test_configured_editor_comes_first_with_its_variable() {
        assert_eq!(
            choices(None, Some("emacs -nw"), &|program| program == "vim").unwrap(),
            [
                choice("$EDITOR: emacs -nw", "emacs", &["-nw"]),
                choice("Vim", "vim", &[]),
            ]
        );
    }

    #[test]
    fn test_visual_takes_precedence_over_editor() {
        assert_eq!(
            choices(Some("emacs"), Some("ed"), &|_| false).unwrap(),
            [choice("$VISUAL: emacs", "emacs", &[])]
        );
    }

    #[test]
    fn test_blank_values_are_skipped() {
        for blank in ["", "  \t"] {
            assert_eq!(
                choices(Some(blank), Some(" ed "), &|_| false).unwrap(),
                [choice("$EDITOR: ed", "ed", &[])]
            );
        }
    }

    #[test]
    fn test_known_editor_is_not_repeated_after_the_configured_one() {
        assert_eq!(
            choices(Some("vim -n"), None, &|program| {
                ["vim", "nvim"].contains(&program)
            })
            .unwrap(),
            [
                choice("$VISUAL: vim -n", "vim", &["-n"]),
                choice("Neovim", "nvim", &[]),
            ]
        );
    }

    #[test]
    fn test_platform_default_is_the_only_choice_when_nothing_is_available() {
        let default = if cfg!(windows) { "notepad" } else { "vi" };

        assert_eq!(
            choices(None, Some(" "), &|_| false).unwrap(),
            [choice(default, default, &[])]
        );
    }

    #[test]
    fn test_arguments_are_split() {
        assert_eq!(
            parse_command("code  --wait --new-window").unwrap(),
            command("code", &["--wait", "--new-window"])
        );
    }

    #[test]
    fn test_quoted_program_with_spaces_is_one_word() {
        assert_eq!(
            parse_command(r#""/opt/my editor/bin/edit" --wait"#).unwrap(),
            command("/opt/my editor/bin/edit", &["--wait"])
        );
    }

    #[test]
    fn test_unbalanced_quotes_are_rejected() {
        assert!(parse_command(r#""code --wait"#).is_err());
    }

    #[test]
    fn test_unquoted_path_to_an_existing_file_is_the_program() {
        let dir = TempDir::new("editor path with spaces");
        let program = dir.path().join("my editor.exe");
        std::fs::write(&program, "").unwrap();
        let program = program.to_str().unwrap();

        assert_eq!(parse_command(program).unwrap(), command(program, &[]));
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
            parse_command(r"C:\tools\new\vim.exe -n").unwrap(),
            command(r"C:\tools\new\vim.exe", &["-n"])
        );
        assert_eq!(
            parse_command(r#""C:\No Such Dir\edit.exe" -n"#).unwrap(),
            command(r"C:\No Such Dir\edit.exe", &["-n"])
        );
    }

    #[test]
    fn test_find_in_path_only_matches_the_given_extensions() {
        let empty = TempDir::new("path_empty");
        let bin = TempDir::new("path_bin");
        // VS Code ships both on Windows, which can only execute `code.cmd`.
        let launcher = bin.path().join("code.cmd");
        let script = bin.path().join("code");
        std::fs::write(&launcher, "").unwrap();
        std::fs::write(&script, "").unwrap();
        std::fs::create_dir(bin.path().join("vim")).unwrap();

        let path = std::env::join_paths([empty.path(), bin.path()]).unwrap();
        let windows = [".exe".to_string(), ".cmd".to_string()];
        let unix = [String::new()];

        assert_eq!(find_in_path("code", &path, &windows), Some(launcher));
        assert_eq!(find_in_path("code", &path, &unix), Some(script));
        assert_eq!(find_in_path("vim", &path, &unix), None);
        assert_eq!(find_in_path("missing", &path, &windows), None);
    }
}
