//! Turning configuration and profiles into a concrete PTY specification.
//!
//! The resolved specification never contains a shell string: either the shell is
//! started with an argument vector, or a profile's `command` vector is executed
//! directly. `sh -c` is never used to interpret configuration values.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use astraterm_config::{Config, CursorStyle, Profile, WorkingDirectory};
use astraterm_core::ProfileId;
use astraterm_pty::PtySpec;

use astraterm_terminal::{CursorShape, EngineOptions};

/// Everything needed to create one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSpec {
    pub pty: PtySpec,
    pub engine: EngineSpec,
    /// Profile that produced this session, if any.
    pub profile: Option<ProfileId>,
    /// Label to show in the tab strip before the application sets a title.
    pub label: Option<String>,
    /// Text typed into the PTY once it starts (never executed through a shell).
    pub startup_input: Option<String>,
}

/// The subset of engine options that depends on configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineSpec {
    pub scrollback: usize,
    pub allow_osc52: bool,
    /// Advertise the Kitty keyboard protocol (on unless configured otherwise).
    pub kitty_keyboard: bool,
    /// Default cursor shape; a program's `DECSCUSR` outranks it.
    pub cursor_shape: CursorShape,
    /// Default cursor blink flag; a program's `DECSCUSR` outranks it.
    pub cursor_blink: bool,
}

impl SessionSpec {
    pub fn engine_options(&self, cols: u16, rows: u16) -> EngineOptions {
        EngineOptions {
            cols,
            rows,
            scrollback: self.engine.scrollback,
            cursor_shape: self.engine.cursor_shape,
            cursor_blink: self.engine.cursor_blink,
            allow_osc52: self.engine.allow_osc52,
            kitty_keyboard: self.engine.kitty_keyboard,
        }
    }
}

/// Maps the configured default cursor style onto the engine's shape.
///
/// Every value the configuration accepts has an engine equivalent, and the match
/// is exhaustive on purpose: a configuration value with no mapping must fail to
/// compile instead of falling back to a shape the user did not choose. The
/// engine's wider set (it also knows `Hidden`) stays reachable through
/// `DECSCUSR` alone.
fn engine_cursor_shape(shape: CursorStyle) -> CursorShape {
    match shape {
        CursorStyle::Block => CursorShape::Block,
        CursorStyle::Beam => CursorShape::Beam,
        CursorStyle::Underline => CursorShape::Underline,
        CursorStyle::Hollow => CursorShape::HollowBlock,
    }
}

/// Resolves the shell program and its arguments.
///
/// `auto` follows `$SHELL` and falls back to `/bin/sh`; an explicit value is used
/// verbatim (it may be a name looked up in `PATH` or an absolute path).
pub fn resolve_shell(config: &Config, profile: Option<&Profile>) -> (String, Vec<String>) {
    if let Some(profile) = profile {
        if !profile.command.is_empty() {
            let mut command = profile.command.clone();
            let program = command.remove(0);
            return (program, command);
        }
        if !profile.shell.trim().is_empty() && profile.shell != "auto" {
            return (profile.shell.clone(), profile.args.clone());
        }
        if !profile.args.is_empty() {
            let (shell, _) = shell_from_config(config);
            return (shell, profile.args.clone());
        }
    }
    shell_from_config(config)
}

fn shell_from_config(config: &Config) -> (String, Vec<String>) {
    let configured = config.terminal.shell.trim();
    if !configured.is_empty() && configured != "auto" {
        return (configured.to_owned(), config.terminal.shell_args.clone());
    }
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .filter(|value| Path::new(value).exists())
        .unwrap_or_else(|| "/bin/sh".to_owned());
    (shell, config.terminal.shell_args.clone())
}

/// Builds a session specification from the configuration.
///
/// `cwd` is the directory a `current`/`inherit` policy resolves against. It is the
/// CLI `--working-directory` for the first window and the parent pane's live
/// directory for a split; on its own it never overrides the policy.
pub fn session_spec(
    config: &Config,
    profile: Option<&Profile>,
    profile_id: Option<ProfileId>,
    cwd: Option<PathBuf>,
    cols: u16,
    rows: u16,
    cell: (u16, u16),
) -> SessionSpec {
    let policy = working_directory_policy(config, profile);
    let directory = resolve_directory(policy, cwd.as_deref())
        .or(cwd)
        .or_else(astraterm_config::schema::home_dir);
    build_spec(config, profile, profile_id, directory, cols, rows, cell)
}

/// Builds the specification for a session created from an existing pane.
///
/// A pane opened from another pane — a new tab, a split (mosaic or floating), and
/// the floating terminal — starts where that pane is *now*: the live directory
/// ([`crate::manager::Session::cwd`], refreshed from the child's own process) outranks
/// the `[terminal] working_directory` policy, and an explicit
/// [`WorkingDirectory::Path`] still outranks both.
///
/// `live_cwd` must be the live value, never the directory the pane was created in.
pub fn session_spec_inheriting(
    config: &Config,
    profile: Option<&Profile>,
    profile_id: Option<ProfileId>,
    live_cwd: Option<PathBuf>,
    cols: u16,
    rows: u16,
    cell: (u16, u16),
) -> SessionSpec {
    let policy = working_directory_policy(config, profile);
    let directory = inherited_directory(policy, live_cwd.as_deref())
        .or_else(astraterm_config::schema::home_dir);
    build_spec(config, profile, profile_id, directory, cols, rows, cell)
}

/// The policy in force for this session: the profile's, else `[terminal]`'s.
fn working_directory_policy<'a>(
    config: &'a Config,
    profile: Option<&'a Profile>,
) -> &'a WorkingDirectory {
    profile
        .and_then(|profile| profile.working_directory.as_ref())
        .unwrap_or(&config.terminal.working_directory)
}

/// The directory a session created from another pane starts in.
///
/// The live directory outranks every policy, but never an explicit path: a
/// configured directory is used as written, so `[terminal] working_directory =
/// "/srv"` and a profile path keep pointing at themselves.
fn inherited_directory(policy: &WorkingDirectory, live: Option<&Path>) -> Option<PathBuf> {
    if matches!(policy, WorkingDirectory::Path(_)) {
        return resolve_directory(policy, live);
    }
    live.filter(|path| path.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| resolve_directory(policy, live))
}

fn build_spec(
    config: &Config,
    profile: Option<&Profile>,
    profile_id: Option<ProfileId>,
    directory: Option<PathBuf>,
    cols: u16,
    rows: u16,
    cell: (u16, u16),
) -> SessionSpec {
    let (program, args) = resolve_shell(config, profile);

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    env.insert("TERM".to_owned(), config.terminal.term.clone());
    env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
    env.insert("ASTRATERM".to_owned(), "1".to_owned());
    env.insert(
        "ASTRATERM_VERSION".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    // Clients that cannot parse an XTVERSION reply still ask this pair who runs
    // them; it is the same naming WezTerm, Ghostty and kitty use, and the same name
    // the version reply carries.
    env.insert(
        "TERM_PROGRAM".to_owned(),
        astraterm_terminal::PROGRAM_NAME.to_owned(),
    );
    env.insert(
        "TERM_PROGRAM_VERSION".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    insert_askpass_env(
        &mut env,
        config,
        session_has_display(),
        askpass_helper_path().as_deref(),
    );
    if let Some(profile) = profile {
        for (key, value) in &profile.env {
            env.insert(key.clone(), value.clone());
        }
    }

    let scrollback = config.terminal.scrollback_lines;
    let startup_input = profile.and_then(|profile| profile.startup_command.clone());

    SessionSpec {
        pty: PtySpec {
            program,
            args,
            cwd: directory,
            env,
            cols: cols.max(1),
            rows: rows.max(1),
            cell_width: cell.0,
            cell_height: cell.1,
        },
        engine: EngineSpec {
            scrollback,
            // Opt-in write-only clipboard support (`osc52 = "write-only"`).
            allow_osc52: config.terminal.osc52 == astraterm_config::Osc52Mode::WriteOnly,
            kitty_keyboard: config.terminal.kitty_keyboard,
            cursor_shape: engine_cursor_shape(config.appearance.cursor),
            cursor_blink: config.appearance.cursor_blink,
        },
        profile: profile_id,
        label: profile
            .and_then(|profile| profile.label.clone())
            .or_else(|| {
                profile
                    .map(|profile| profile.name.clone())
                    .filter(|name| !name.is_empty())
            }),
        startup_input,
    }
}

/// Adds the askpass variables a session inherits to `env`.
///
/// The helper is the `astraterm-askpass` entry point next to this binary (S1), so
/// `ssh`, `ssh-add`, `sudo -A` and `git` re-exec it as `<path>/astraterm-askpass
/// <prompt>` and one window asks for the secret instead of the terminal. A profile's
/// own `env` is merged after this, so it still wins over every key set here.
///
/// `has_display` is the caller's reading of `WAYLAND_DISPLAY`/`DISPLAY`: with no usable
/// display the helper cannot open its window, and `ssh_require = "force"` would make
/// that a failed prompt instead of a terminal one, so a headless session exports none
/// of the four variables and keeps exactly the prompts it had before this feature (S7).
/// `helper` is the entry point [`askpass_helper_path`] found to exist: those protocols
/// exec the value they are given, so a path that is not there is worse than no helper
/// at all (S6).
fn insert_askpass_env(
    env: &mut BTreeMap<String, String>,
    config: &Config,
    has_display: bool,
    helper: Option<&Path>,
) {
    if !has_display || !config.askpass.enabled {
        return;
    }
    let Some(helper) = helper else {
        // No entry point to run: export none of them and let the spawn proceed. A
        // path that cannot run would make `sudo`/`ssh` fail where they would otherwise
        // have prompted normally, which is what a binary that was never installed
        // would do.
        return;
    };
    let helper = helper.to_string_lossy().into_owned();
    env.insert("SSH_ASKPASS".to_owned(), helper.clone());
    if config.askpass.sudo {
        env.insert("SUDO_ASKPASS".to_owned(), helper.clone());
    }
    if config.askpass.git {
        env.insert("GIT_ASKPASS".to_owned(), helper.clone());
    }
    env.insert(
        "SSH_ASKPASS_REQUIRE".to_owned(),
        config.askpass.ssh_require.label().to_owned(),
    );
}

/// Whether this process has a display the askpass window can be created on (S7).
///
/// An empty value is not a display: a variable exported with nothing in it would
/// produce a helper that cannot run, which is exactly the failure this gate removes.
fn session_has_display() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// The entry point the installer puts next to the binary (S1).
const ASKPASS_ENTRY_POINT: &str = "astraterm-askpass";

/// Absolute path of the askpass entry point next to the running binary (S1).
///
/// `current_exe` is canonicalised when that succeeds, so a symlinked launcher still
/// finds the entry point next to the real binary; the unresolved path is used when it
/// does not.
fn askpass_helper_path() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    askpass_entry_point(&std::fs::canonicalize(&path).unwrap_or(path))
}

/// `exe`'s sibling entry point, only when that path exists and resolves to `exe` (S1, S6).
///
/// The identity check is the point of this function. A file named `astraterm-askpass`
/// beside the binary would otherwise be trusted merely for existing, so an executable
/// dropped into a directory another user can write would become the helper that receives
/// the passwords typed into its window. Only a link that resolves back to this very
/// binary passes.
///
/// This is also the whole gate for a binary that was never installed — a bare `cargo run`,
/// a tarball unpacked into a temporary directory — so a session spawned from it exports
/// nothing and keeps exactly the prompts it had before this feature.
fn askpass_entry_point(exe: &Path) -> Option<PathBuf> {
    let entry = exe.with_file_name(ASKPASS_ENTRY_POINT);
    if !entry.exists() {
        return None;
    }
    let same_file = match (std::fs::canonicalize(&entry), std::fs::canonicalize(exe)) {
        (Ok(entry), Ok(exe)) => entry == exe,
        _ => false,
    };
    same_file.then_some(entry)
}

/// Resolves a policy against `current` and falls back to home when the result is
/// not an existing directory.
fn resolve_directory(policy: &WorkingDirectory, current: Option<&Path>) -> Option<PathBuf> {
    let resolved = policy.resolve(current)?;
    if resolved.is_dir() {
        Some(resolved)
    } else {
        // A configured directory may disappear between runs; fall back to home.
        astraterm_config::schema::home_dir().filter(|home| home.is_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The askpass variables a session inherits, built with an entry point that exists.
    fn askpass_env(config: &Config) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        insert_askpass_env(
            &mut env,
            config,
            true,
            Some(Path::new("/opt/astraterm/astraterm-askpass")),
        );
        env
    }

    /// Shape a new pane paints when no program has asked for one.
    fn default_painted_shape(config: &Config) -> astraterm_terminal::CursorVisual {
        let mut engine = astraterm_terminal::TerminalEngine::new(
            session_spec(config, None, None, None, 40, 10, (8, 16)).engine_options(40, 10),
        );
        engine
            .snapshot()
            .cursor
            .expect("a fresh pane shows its cursor")
            .shape
    }

    #[test]
    fn the_configured_cursor_is_the_shape_a_new_pane_paints() {
        // S2: with no `DECSCUSR` written yet, the configured shape is the default,
        // for every value the configuration accepts.
        for (configured, expected) in [
            (
                astraterm_config::CursorStyle::Block,
                astraterm_terminal::CursorVisual::Block,
            ),
            (
                astraterm_config::CursorStyle::Beam,
                astraterm_terminal::CursorVisual::Beam,
            ),
            (
                astraterm_config::CursorStyle::Underline,
                astraterm_terminal::CursorVisual::Underline,
            ),
            (
                astraterm_config::CursorStyle::Hollow,
                astraterm_terminal::CursorVisual::HollowBlock,
            ),
        ] {
            let mut config = Config::default();
            config.appearance.cursor = configured;
            assert_eq!(
                default_painted_shape(&config),
                expected,
                "configured `{}` must be the default a new pane paints",
                configured.label()
            );
        }
    }

    #[test]
    fn auto_shell_follows_the_environment() {
        let config = Config::default();
        let (program, _) = resolve_shell(&config, None);
        assert!(
            program.starts_with('/'),
            "resolved shell must be absolute: {program}"
        );
    }

    #[test]
    fn explicit_shell_wins_over_the_environment() {
        let mut config = Config::default();
        config.terminal.shell = "/bin/sh".to_owned();
        assert_eq!(resolve_shell(&config, None).0, "/bin/sh");
    }

    #[test]
    fn profile_command_is_used_as_an_argument_vector() {
        let config = Config::default();
        let mut profile = Profile::new("ssh");
        profile.command = vec!["ssh".to_owned(), "production".to_owned()];
        let (program, args) = resolve_shell(&config, Some(&profile));
        assert_eq!(program, "ssh");
        assert_eq!(args, vec!["production".to_owned()]);
    }

    #[test]
    fn profile_shell_and_args_override_the_global_shell() {
        let config = Config::default();
        let mut profile = Profile::new("login");
        profile.shell = "/bin/zsh".to_owned();
        profile.args = vec!["-l".to_owned()];
        let (program, args) = resolve_shell(&config, Some(&profile));
        assert_eq!(program, "/bin/zsh");
        assert_eq!(args, vec!["-l".to_owned()]);
    }

    #[test]
    fn session_spec_identifies_astraterm_to_the_child() {
        // Clients ask who runs them before trusting a capability: `TERM_PROGRAM` and
        // its version are what they read when they cannot parse an XTVERSION reply.
        let config = Config::default();
        let spec = session_spec(&config, None, None, None, 80, 24, (8, 16));
        assert_eq!(
            spec.pty.env.get("TERM_PROGRAM").map(String::as_str),
            Some("AstraTerm")
        );
        assert_eq!(
            spec.pty.env.get("TERM_PROGRAM_VERSION").map(String::as_str),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn session_spec_sets_term_and_environment() {
        let mut config = Config::default();
        config.terminal.term = "screen-256color".to_owned();
        let mut env = BTreeMap::new();
        env.insert("PROJECT".to_owned(), "astraterm".to_owned());
        let mut profile = Profile::new("work");
        profile.env = env;

        let spec = session_spec(&config, Some(&profile), None, None, 80, 24, (8, 16));
        assert_eq!(
            spec.pty.env.get("TERM").map(String::as_str),
            Some("screen-256color")
        );
        assert_eq!(
            spec.pty.env.get("COLORTERM").map(String::as_str),
            Some("truecolor")
        );
        assert_eq!(
            spec.pty.env.get("PROJECT").map(String::as_str),
            Some("astraterm")
        );
        assert_eq!(spec.engine.scrollback, config.terminal.scrollback_lines);
        assert!(!spec.engine.allow_osc52, "OSC 52 stays disabled by default");
        let mut osc52_config = config.clone();
        osc52_config.terminal.osc52 = astraterm_config::Osc52Mode::WriteOnly;
        let osc52_spec = session_spec(&osc52_config, None, None, None, 80, 24, (8, 16));
        assert!(
            osc52_spec.engine.allow_osc52,
            "write-only OSC 52 enables allow_osc52 on new sessions"
        );
        assert!(
            spec.engine.kitty_keyboard,
            "the Kitty keyboard protocol is advertised by default"
        );
    }

    #[test]
    fn session_spec_prefers_the_profile_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let mut profile = Profile::new("work");
        profile.working_directory = Some(WorkingDirectory::Path(dir.path().to_path_buf()));
        let spec = session_spec(&config, Some(&profile), None, None, 80, 24, (8, 16));
        assert_eq!(spec.pty.cwd.as_deref(), Some(dir.path()));
    }

    #[test]
    fn a_missing_working_directory_falls_back_home() {
        let config = Config::default();
        let mut profile = Profile::new("work");
        profile.working_directory = Some(WorkingDirectory::Path("/definitely/gone".into()));
        let spec = session_spec(&config, Some(&profile), None, None, 80, 24, (8, 16));
        assert_ne!(
            spec.pty.cwd.as_deref(),
            Some(std::path::Path::new("/definitely/gone"))
        );
    }

    #[test]
    fn the_floating_terminal_starts_in_the_panes_live_directory() {
        // `open_floating` passes the focused pane's live cwd. The default policy is
        // `home`, which must not win over it (S1, S4).
        let live = tempfile::tempdir().unwrap();
        let config = Config::default();
        let spec = session_spec_inheriting(
            &config,
            None,
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(live.path()));
    }

    #[test]
    fn a_new_tab_starts_in_the_panes_live_directory() {
        // `open_tab` passes the focused pane's live cwd and its profile; a profile
        // without a `working_directory` leaves the default `home` policy in force
        // (S3, S4).
        let live = tempfile::tempdir().unwrap();
        let config = Config::default();
        let profile = Profile::new("work");
        let spec = session_spec_inheriting(
            &config,
            Some(&profile),
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(live.path()));
    }

    #[test]
    fn an_explicit_path_wins_over_the_panes_live_directory() {
        // An explicit `WorkingDirectory::Path` still outranks the live directory
        // (S4), whether it comes from `[terminal]` or from the profile.
        let live = tempfile::tempdir().unwrap();
        let configured = tempfile::tempdir().unwrap();
        let profile_dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.terminal.working_directory = WorkingDirectory::Path(configured.path().to_path_buf());
        let spec = session_spec_inheriting(
            &config,
            None,
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(configured.path()));

        let mut profile = Profile::new("work");
        profile.working_directory = Some(WorkingDirectory::Path(profile_dir.path().to_path_buf()));
        let spec = session_spec_inheriting(
            &config,
            Some(&profile),
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(profile_dir.path()));
    }

    #[test]
    fn a_deleted_live_directory_falls_back_to_the_configured_policy() {
        let config = Config::default();
        let spec = session_spec_inheriting(
            &config,
            None,
            None,
            Some(PathBuf::from("/definitely/gone")),
            80,
            24,
            (8, 16),
        );
        assert_eq!(
            spec.pty.cwd,
            astraterm_config::schema::home_dir().filter(|home| home.is_dir())
        );
    }

    #[test]
    fn a_split_starts_in_the_panes_live_directory() {
        // `split_pane` and `split_floating` inherit the focused pane's live directory
        // even under the default `home` policy, while an explicit path still wins.
        let live = tempfile::tempdir().unwrap();
        let config = Config::default();
        let spec = session_spec_inheriting(
            &config,
            None,
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(live.path()));
    }

    #[test]
    fn a_split_still_resolves_a_current_policy_to_the_panes_live_directory() {
        // PRESERVE: `split_pane` keeps passing the parent's directory as the
        // directory a `current`/`inherit` policy resolves against.
        let live = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.terminal.working_directory = WorkingDirectory::Policy("current".to_owned());
        let spec = session_spec(
            &config,
            None,
            None,
            Some(live.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(spec.pty.cwd.as_deref(), Some(live.path()));
    }

    #[test]
    fn the_first_window_keeps_using_the_configured_policy() {
        // PRESERVE: `fresh_workspace` passes `--working-directory`, and the default
        // `home` policy still ignores it, exactly as before.
        let cli = tempfile::tempdir().unwrap();
        let config = Config::default();
        let spec = session_spec(
            &config,
            None,
            None,
            Some(cli.path().to_path_buf()),
            80,
            24,
            (8, 16),
        );
        assert_eq!(
            spec.pty.cwd,
            astraterm_config::schema::home_dir().filter(|home| home.is_dir())
        );
    }

    #[test]
    fn startup_command_is_carried_as_input_not_as_a_shell_string() {
        let config = Config::default();
        let mut profile = Profile::new("dev");
        profile.startup_command = Some("nvim .".to_owned());
        let spec = session_spec(&config, Some(&profile), None, None, 80, 24, (8, 16));
        assert_eq!(spec.startup_input.as_deref(), Some("nvim ."));
        assert!(
            spec.pty.args.is_empty(),
            "startup commands must not become argv"
        );
    }

    #[test]
    fn a_session_inherits_the_askpass_environment_by_default() {
        // S6: `enabled` defaults on, so every session spawned here asks through the
        // window and points at the `astraterm-askpass` entry point (S1).
        let env = askpass_env(&Config::default());
        for key in ["SSH_ASKPASS", "SUDO_ASKPASS", "GIT_ASKPASS"] {
            assert_eq!(
                env.get(key).map(String::as_str),
                Some("/opt/astraterm/astraterm-askpass"),
                "{key} points at the askpass entry point"
            );
        }
        assert_eq!(
            env.get("SSH_ASKPASS_REQUIRE").map(String::as_str),
            Some("force"),
            "force is the default, so the window appears even with a terminal"
        );
    }

    #[test]
    fn the_helper_is_the_sibling_entry_point_and_only_when_it_exists() {
        // S1, S6: the protocols exec the value they are given, so the path has to be
        // the entry point next to the binary and it has to exist.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let exe = dir.path().join("astraterm");
        assert_eq!(
            askpass_entry_point(&exe),
            None,
            "a binary that was never installed has no entry point beside it"
        );
        std::fs::write(&exe, b"binary").expect("the binary");

        // A file with the entry point's name that is not this binary is an impostor: in
        // a directory another user can write, it would receive the typed passwords.
        let impostor = dir.path().join("astraterm-askpass");
        std::fs::write(&impostor, b"#!/bin/sh\ncat /dev/null\n").expect("the impostor");
        assert_eq!(
            askpass_entry_point(&exe),
            None,
            "an executable that is not this binary is refused"
        );

        // What the installer creates: a link back to the binary itself.
        std::fs::remove_file(&impostor).expect("replace the impostor");
        std::os::unix::fs::symlink("astraterm", &impostor).expect("the entry point link");
        assert_eq!(
            askpass_entry_point(&exe),
            Some(impostor.clone()),
            "the entry point is the sibling of the running binary, when it links to it"
        );

        // And a session built without one exports none of the four (S6).
        let mut env = BTreeMap::new();
        insert_askpass_env(&mut env, &Config::default(), true, None);
        assert!(
            env.is_empty(),
            "a missing entry point exports nothing: {env:?}"
        );
    }

    #[test]
    fn a_session_without_a_display_exports_no_askpass_variable() {
        // S7: with no display the helper cannot run, and `ssh_require = "force"`
        // would turn that into a failed prompt, so none of the four is exported.
        let mut env = BTreeMap::new();
        insert_askpass_env(
            &mut env,
            &Config::default(),
            false,
            Some(Path::new("/opt/astraterm/astraterm-askpass")),
        );
        assert!(env.is_empty(), "nothing is exported: {env:?}");
    }

    #[test]
    fn the_askpass_switches_drop_only_the_variable_they_gate() {
        let mut config = Config::default();
        config.askpass.sudo = false;
        let env = askpass_env(&config);
        assert!(env.contains_key("SSH_ASKPASS"));
        assert!(env.contains_key("SSH_ASKPASS_REQUIRE"));
        assert!(!env.contains_key("SUDO_ASKPASS"));
        assert!(env.contains_key("GIT_ASKPASS"));

        let mut config = Config::default();
        config.askpass.git = false;
        let env = askpass_env(&config);
        assert!(!env.contains_key("GIT_ASKPASS"));
        assert!(env.contains_key("SUDO_ASKPASS"));

        // The configured mode is the value exported.
        let mut config = Config::default();
        config.askpass.ssh_require = astraterm_config::SshAskpassRequire::Never;
        assert_eq!(
            askpass_env(&config)
                .get("SSH_ASKPASS_REQUIRE")
                .map(String::as_str),
            Some("never")
        );
    }

    #[test]
    fn a_disabled_askpass_table_exports_nothing() {
        // S6: with `enabled = false` the environment is exactly what it was before
        // the feature.
        let mut config = Config::default();
        config.askpass.enabled = false;
        let env = askpass_env(&config);
        for key in [
            "SSH_ASKPASS",
            "SUDO_ASKPASS",
            "GIT_ASKPASS",
            "SSH_ASKPASS_REQUIRE",
        ] {
            assert!(!env.contains_key(key), "{key} must not be exported");
        }
        let spec = session_spec(&config, None, None, None, 80, 24, (8, 16));
        assert_eq!(
            spec.pty.env.get("TERM").map(String::as_str),
            Some(config.terminal.term.as_str())
        );
        assert_eq!(spec.pty.env.get("ASTRATERM").map(String::as_str), Some("1"));
    }

    #[test]
    fn a_profile_environment_still_wins_over_askpass() {
        // S6: a profile's own `env` is merged last, so one of these keys set by the
        // user is the value the child sees.
        let config = Config::default();
        let mut profile = Profile::new("legacy");
        profile
            .env
            .insert("SSH_ASKPASS".to_owned(), "/usr/bin/ssh-askpass".to_owned());
        let spec = session_spec(&config, Some(&profile), None, None, 80, 24, (8, 16));
        assert_eq!(
            spec.pty.env.get("SSH_ASKPASS").map(String::as_str),
            Some("/usr/bin/ssh-askpass")
        );
    }

    #[test]
    fn engine_options_use_requested_dimensions() {
        let config = Config::default();
        let spec = session_spec(&config, None, None, None, 132, 43, (8, 16));
        let options = spec.engine_options(132, 43);
        assert_eq!(options.cols, 132);
        assert_eq!(options.rows, 43);
        assert_eq!(options.scrollback, config.terminal.scrollback_lines);
        assert_eq!(options.kitty_keyboard, config.terminal.kitty_keyboard);
    }

    #[test]
    fn kitty_keyboard_follows_the_configuration() {
        let mut config = Config::default();
        config.terminal.kitty_keyboard = false;
        let spec = session_spec(&config, None, None, None, 80, 24, (8, 16));
        assert!(!spec.engine.kitty_keyboard);
        assert!(!spec.engine_options(80, 24).kitty_keyboard);
    }
}
