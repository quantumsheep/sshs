use anyhow::anyhow;
use handlebars::Handlebars;
use itertools::Itertools;
use serde::Serialize;
use std::collections::VecDeque;
use std::process::Command;

use crate::searchable::SearchableItem;
use crate::ssh_config::{self, parser_error::ParseError, HostVecExt};

#[derive(Debug, Serialize, Clone)]
pub struct Host {
    pub name: String,
    pub aliases: String,
    pub user: Option<String>,
    pub destination: String,
    pub port: Option<String>,
    pub proxy_command: Option<String>,
    /// The `Host` block this entry was read from, when it maps to exactly one.
    #[serde(skip)]
    pub source: Option<ssh_config::SourceSpan>,
}

impl SearchableItem for Host {
    fn search_texts(&self) -> Vec<&str> {
        vec![&self.name, &self.aliases, &self.destination]
    }
}

impl Host {
    /// Renders a Handlebars template using the host's fields.
    ///
    /// # Errors
    ///
    /// Will return `Err` if the template cannot be rendered.
    pub fn render_command_template(&self, pattern: &str) -> anyhow::Result<String> {
        let handlebars = Handlebars::new();
        Ok(handlebars.render_template(pattern, &self)?)
    }

    /// Renders the given template and spawns it as a command, waiting for it to exit.
    ///
    /// # Errors
    ///
    /// Will return `Err` if the command cannot be parsed or executed.
    pub fn spawn_command_template(
        &self,
        pattern: &str,
    ) -> anyhow::Result<std::process::ExitStatus> {
        let rendered_command = self.render_command_template(pattern)?;

        println!("Running command: {rendered_command}");

        let mut args = shlex::split(&rendered_command)
            .ok_or(anyhow!("Failed to parse command: {rendered_command}"))?
            .into_iter()
            .collect::<VecDeque<String>>();
        let command = args.pop_front().ok_or(anyhow!("Failed to get command"))?;

        Ok(Command::new(command).args(args).spawn()?.wait()?)
    }
}

/// Expands the `%h` and `%n` tokens that `ssh_config` allows in `HostName`,
/// both standing for the host name given on the command line.
fn expand_hostname_tokens(hostname: &str, name: &str) -> String {
    let mut expanded = String::with_capacity(hostname.len());
    let mut chars = hostname.chars();

    while let Some(c) = chars.next() {
        if c != '%' {
            expanded.push(c);
            continue;
        }

        match chars.next() {
            Some('h' | 'n') => expanded.push_str(name),
            Some('%') | None => expanded.push('%'),
            Some(other) => {
                expanded.push('%');
                expanded.push(other);
            }
        }
    }

    expanded
}

#[derive(Debug)]
pub enum ParseConfigError {
    Io(std::io::Error),
    SshConfig(ParseError),
}

impl From<std::io::Error> for ParseConfigError {
    fn from(e: std::io::Error) -> Self {
        ParseConfigError::Io(e)
    }
}

impl From<ParseError> for ParseConfigError {
    fn from(e: ParseError) -> Self {
        ParseConfigError::SshConfig(e)
    }
}

/// # Errors
///
/// Will return `Err` if the SSH configuration file cannot be parsed.
pub fn parse_config(raw_path: &String) -> Result<Vec<Host>, ParseConfigError> {
    let normalized_path = shellexpand::tilde(&raw_path).to_string();
    let path = std::fs::canonicalize(normalized_path)?;

    let hosts = ssh_config::Parser::new()
        .parse_file(path)?
        .apply_patterns()
        .apply_name_to_empty_hostname()
        .merge_same_hosts()
        .iter()
        .map(|host| {
            let name = host.get_patterns().first().cloned().unwrap_or_default();
            let destination = host
                .get(&ssh_config::EntryType::Hostname)
                .unwrap_or_default();
            let destination = expand_hostname_tokens(&destination, &name);

            Host {
                aliases: host.get_patterns().iter().skip(1).join(", "),
                user: host.get(&ssh_config::EntryType::User),
                port: host.get(&ssh_config::EntryType::Port),
                proxy_command: host.get(&ssh_config::EntryType::ProxyCommand),
                source: host.source().cloned(),
                name,
                destination,
            }
        })
        .collect();

    Ok(hosts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_TEMPLATE: &str = r#"ssh "{{{name}}}""#;

    fn testdata(name: &str) -> String {
        crate::test_support::testdata(name)
            .to_string_lossy()
            .into_owned()
    }

    fn load(config: &str) -> Vec<Host> {
        parse_config(&testdata(config)).expect("failed to parse config")
    }

    #[test]
    fn test_source_kept_for_single_block_and_dropped_for_merged_blocks() {
        let path = std::env::temp_dir().join(format!("sshs_{}_merge.conf", std::process::id()));
        std::fs::write(
            &path,
            "Host a\n  HostName h\n  User x\nHost b\n  HostName h\n  User x\nHost c d\n  User y\n",
        )
        .unwrap();
        let hosts = parse_config(&path.to_string_lossy().into_owned()).unwrap();
        std::fs::remove_file(&path).ok();

        let a = hosts.iter().find(|h| h.name == "a").unwrap();
        assert_eq!(a.aliases, "b");
        assert!(a.source.is_none(), "a and b come from two blocks");

        // Without a HostName, `Host c d` is listed as two rows that both
        // point at the same block.
        let c = hosts.iter().find(|h| h.name == "c").unwrap();
        let d = hosts.iter().find(|h| h.name == "d").unwrap();
        let span = c.source.as_ref().unwrap();
        assert_eq!((span.start, span.end), (7, 8));
        assert_eq!(c.source, d.source);
    }

    #[test]
    fn test_render_basic() {
        let hosts = load("basic.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "example""#
        );
    }

    #[test]
    fn test_render_global_settings() {
        let hosts = load("global_settings.conf");
        assert_eq!(hosts.len(), 2);
        assert_eq!(
            hosts[0].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "server1""#
        );
        assert_eq!(
            hosts[1].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "server2""#
        );
    }

    #[test]
    fn test_render_comments() {
        let hosts = load("comments.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "test""#
        );
    }

    #[test]
    fn test_render_unknown_entry() {
        let hosts = load("unknown_entry.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "test""#
        );
    }

    #[test]
    fn test_render_spaces_in_name() {
        let hosts = load("spaces_in_name.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "my Lab");
        assert_eq!(hosts[0].destination, "192.168.1.2");
        // Default template embeds the name — the space causes SSH to reject it.
        // The destination-based template is the correct workaround.
        assert_eq!(
            hosts[0].render_command_template(DEFAULT_TEMPLATE).unwrap(),
            r#"ssh "my Lab""#
        );
        assert_eq!(
            hosts[0]
                .render_command_template(r#"ssh "{{{destination}}}""#)
                .unwrap(),
            r#"ssh "192.168.1.2""#
        );
    }

    #[test]
    fn test_hostname_tokens_expand_to_host_name() {
        let hosts = load("token_hostname.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].destination, "server1.example.com");
        assert_eq!(
            hosts[0]
                .render_command_template(r#"ssh "{{{destination}}}""#)
                .unwrap(),
            r#"ssh "server1.example.com""#
        );
    }

    #[test]
    fn test_render_custom_template_fields() {
        let hosts = load("basic.conf");
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0]
                .render_command_template(r"ssh -p {{{port}}} {{{user}}}@{{{destination}}}")
                .unwrap(),
            "ssh -p 22 testuser@example"
        );
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    fn testdata(name: &str) -> String {
        crate::test_support::testdata(name)
            .to_string_lossy()
            .into_owned()
    }

    /// Builds an SSH template that uses the test key and disables host key checking.
    /// The Handlebars fields `{{{port}}}`, `{{{user}}}` and `{{{destination}}}` are
    /// filled in at render time from the parsed host.
    fn docker_ssh_template() -> String {
        let key = crate::test_support::testdata("ssh/test_key");

        // Git only tracks the executable bit, not full file modes, so the key's
        // permissions are not guaranteed to survive a checkout. OpenSSH refuses
        // to use a private key that is group/other readable, so pin it down here.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))
                .expect("failed to set test key permissions");
        }

        let key = key.to_string_lossy().into_owned();
        format!("ssh -i {key}")
            + " -o StrictHostKeyChecking=no"
            + " -o UserKnownHostsFile=/dev/null"
            + r" -p {{{port}}} {{{user}}}@{{{destination}}} echo connected"
    }

    #[test]
    #[ignore = "needs the Docker SSH server from docker-compose.yml"]
    fn test_run_command_template_docker() {
        let hosts = parse_config(&testdata("docker.conf")).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "Test Server");
        assert_eq!(hosts[0].destination, "127.0.0.1");

        // Use spawn_command_template rather than run_command_template: the latter
        // calls std::process::exit() on a non-zero exit status, which would abort
        // the whole test binary instead of just failing this test.
        let status = hosts[0]
            .spawn_command_template(&docker_ssh_template())
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "needs the Docker SSH server from docker-compose.yml"]
    fn test_run_command_template_spaces_in_name() {
        let hosts = parse_config(&testdata("spaces_docker.conf")).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "my Lab");
        assert_eq!(hosts[0].destination, "127.0.0.1");

        // The default template (`ssh "{{{name}}}"`) would pass "my Lab" as the
        // SSH target, which SSH rejects with "hostname contains invalid characters"
        // (issue #60). The destination-based template correctly uses the HostName.
        let status = hosts[0]
            .spawn_command_template(&docker_ssh_template())
            .unwrap();
        assert!(status.success());
    }
}
