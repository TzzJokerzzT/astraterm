//! Command-line interface.

use std::path::PathBuf;

use clap::Parser;

/// AstraTerm — a fast, native terminal emulator for Linux.
#[derive(Parser, Debug, Clone, Default)]
#[command(
    name = "astraterm",
    version,
    about = "AstraTerm is a native Rust terminal emulator with built-in tabs and splits",
    long_about = None,
    // The helper mode itself stays hidden (see `askpass` below), but a user who
    // wonders where the password window comes from has to find it here.
    after_help = "Password and passphrase prompts open in a window: ssh, ssh-add, sudo -A and git\n\
                  ask through the standard askpass protocol. See docs/INSTALL.md, section\n\
                  Password prompts.",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Start the first session in this directory.
    #[arg(long, value_name = "DIR")]
    pub working_directory: Option<PathBuf>,

    /// Start with a named profile from the configuration.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    /// Run this command instead of the login shell, as an argument vector.
    ///
    /// The argument vector is passed straight to the PTY: no shell interprets it.
    #[arg(long, value_name = "ARGV", num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,

    /// Window title for the first tab.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// Use this configuration file instead of ~/.config/astraterm/config.toml.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Open a new window even when another one is already running.
    #[arg(long = "new-window")]
    pub new_window: bool,

    /// Ask for a password or passphrase and print it to stdout.
    ///
    /// This is the askpass protocol entry point, not a user-facing flag: `ssh`,
    /// `ssh-add`, `sudo -A` and `git` run it through `SSH_ASKPASS`, `SUDO_ASKPASS` and
    /// `GIT_ASKPASS`. It reads no configuration and starts no session; it shows one
    /// window and exits as soon as it has the answer.
    #[arg(long, value_name = "PROMPT", hide = true)]
    pub askpass: Option<String>,

    /// Enable verbose logging (equivalent to RUST_LOG=astraterm=debug).
    #[arg(long)]
    pub debug: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_documented_invocations() {
        let cli = Cli::parse_from(["astraterm", "--working-directory", "/tmp"]);
        assert_eq!(
            cli.working_directory.as_deref(),
            Some(std::path::Path::new("/tmp"))
        );

        let cli = Cli::parse_from(["astraterm", "--profile", "work"]);
        assert_eq!(cli.profile.as_deref(), Some("work"));

        let cli = Cli::parse_from(["astraterm", "--title", "Backend"]);
        assert_eq!(cli.title.as_deref(), Some("Backend"));

        let cli = Cli::parse_from(["astraterm", "--new-window"]);
        assert!(cli.new_window);
    }

    #[test]
    fn command_is_kept_as_an_argument_vector() {
        let cli = Cli::parse_from(["astraterm", "--command", "ssh", "production"]);
        assert_eq!(cli.command, vec!["ssh".to_owned(), "production".to_owned()]);
    }

    #[test]
    fn command_forward_flags_to_the_program() {
        let cli = Cli::parse_from(["astraterm", "--command", "nvim", "-u", "NONE"]);
        assert_eq!(
            cli.command,
            vec!["nvim".to_owned(), "-u".to_owned(), "NONE".to_owned()]
        );
    }

    #[test]
    fn reported_version_is_the_workspace_version() {
        // One version for the whole project: the workspace version in the root
        // Cargo.toml, which the binary inherits, so `astraterm --version` cannot
        // drift from the packaged release. Read the declared version instead of
        // hard-coding it, or this guard rots on every bump.
        let workspace = include_str!("../../../Cargo.toml");
        let declared = workspace
            .lines()
            .find_map(|line| line.strip_prefix("version = \""))
            .and_then(|rest| rest.split('"').next())
            .expect("the root Cargo.toml declares the workspace version");
        assert_eq!(env!("CARGO_PKG_VERSION"), declared);

        let error = Cli::try_parse_from(["astraterm", "--version"])
            .expect_err("--version prints the version instead of parsing arguments");
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string(),
            format!("astraterm {}\n", env!("CARGO_PKG_VERSION")),
            "--version must print the version the binary was built with"
        );
    }

    #[test]
    fn askpass_prompt_is_kept_verbatim() {
        // The prompt is the caller's wording and is shown exactly as received.
        let cli = Cli::parse_from(["astraterm", "--askpass", "Password for user@host: "]);
        assert_eq!(cli.askpass.as_deref(), Some("Password for user@host: "));
        assert!(cli.working_directory.is_none());
    }

    #[test]
    fn askpass_mode_is_hidden_from_help() {
        // A helper mode: `ssh` and `sudo` invoke it, a user never types it.
        for help in [
            Cli::command().render_help().to_string(),
            Cli::command().render_long_help().to_string(),
        ] {
            assert!(
                !help.contains("--askpass"),
                "the askpass mode must stay hidden: {help}"
            );
        }
    }

    #[test]
    fn help_mentions_the_password_window_without_the_flag() {
        // S8: the help explains where password prompts come from, while the helper
        // argument itself stays out of the argument list (see the test above).
        let help = Cli::command().render_help().to_string();
        let lowered = help.to_lowercase();
        assert!(
            lowered.contains("password") && lowered.contains("window"),
            "the help must explain the password window: {help}"
        );
        assert!(
            !help.contains("--askpass"),
            "the helper mode stays hidden: {help}"
        );
    }

    #[test]
    fn defaults_are_empty() {
        let cli = Cli::parse_from(["astraterm"]);
        assert!(cli.working_directory.is_none());
        assert!(cli.command.is_empty());
        assert!(!cli.debug);
        assert!(cli.askpass.is_none());
    }
}
