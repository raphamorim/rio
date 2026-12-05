//! Automatic shell integration.
//!
//! Rio embeds small per-shell scripts that report the working
//! directory to the terminal (OSC 7, `kitty-shell-cwd://` flavor) on
//! every prompt and directory change; the zsh one also marks prompts
//! and commands with OSC 133 (`A`/`B` around the prompt, `C` before a
//! command runs, `D` with its status when it ends), which drives
//! `[notify-on-command-finish]`. fish 4 sends those marks itself. At
//! spawn time the scripts are
//! written under the user's cache directory (once per rio version)
//! and the child is pointed at them. zsh and fish load through the
//! environment alone: `ZDOTDIR` for zsh (the user's value is preserved
//! in `RIO_ZSH_ZDOTDIR` and restored before any of their configuration
//! runs) and an `XDG_DATA_DIRS` prepend for fish, whose
//! `vendor_conf.d` loads from there (the script restores the original
//! value so the prepend never leaks to child processes). PowerShell
//! has no environment hook, so a bare spawn (no configured args) is
//! rewritten to `-NoExit -EncodedCommand <script>` carrying the script
//! inline, which runs after the user's profile and is exempt from
//! execution policy (the default Windows client policy blocks script
//! FILES, so a dot-sourced file would error in every pane). bash reads
//! a startup file named by the environment only in POSIX mode, so a
//! unix bash spawn gets `--posix` with `ENV` naming rio's script, which
//! leaves POSIX mode and reads the user's startup files itself (see
//! [`bash_integration`]). cmd.exe, whose only hook is a machine-wide
//! registry key, is left untouched, and every
//! integrated pane exports `RIO_SHELL_INTEGRATION` pointing at the
//! script directory so any shell can source the integration manually.
//!
//! Old versions' script directories are deliberately left in place: a
//! concurrently running older rio still spawns shells whose `ZDOTDIR`
//! points into its own directory, and deleting it would make zsh skip
//! the user's entire configuration.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const ZSH_ZSHENV: &str = include_str!("zshenv.zsh");
const ZSH_INTEGRATION: &str = include_str!("rio-integration.zsh");
const FISH_INTEGRATION: &str = include_str!("rio.fish");
const POWERSHELL_INTEGRATION: &str = include_str!("rio.ps1");
const BASH_INTEGRATION: &str = include_str!("rio.bash");

/// Everything shell integration wants applied to one spawn: extra
/// environment, and for PowerShell and bash a replacement `(program, args)`
/// command (the program stays `None` when the shell was unconfigured,
/// so platform default-shell handling such as macOS `login(1)` still
/// wraps the spawn).
#[derive(Default)]
pub struct SpawnIntegration {
    pub env: Vec<(String, String)>,
    pub command: Option<(Option<String>, Vec<String>)>,
}

/// Resolve the shell once and derive both integration halves from it.
/// Empty when the scripts could not be written.
pub fn prepare(shell_program: Option<&str>, args: &[String]) -> SpawnIntegration {
    let program = resolved_shell(shell_program);
    let shell_name = shell_display_name(&program);
    let Some(dir) = integration_dir() else {
        return SpawnIntegration::default();
    };
    let mut env = env_pairs(
        &shell_name,
        dir,
        std::env::var("ZDOTDIR").ok(),
        std::env::var("XDG_DATA_DIRS").ok(),
    );
    env.push((
        "RIO_SHELL_INTEGRATION".to_string(),
        dir.to_string_lossy().to_string(),
    ));
    #[cfg(unix)]
    if shell_name == "bash" {
        if is_apple_system_bash(&program) {
            tracing::info!("shell integration skipped: macOS's /bin/bash ignores ENV");
            return SpawnIntegration { env, command: None };
        }
        let bash = bash_integration(
            shell_program,
            args,
            dir,
            std::env::var("ENV").ok(),
            std::env::var_os("HISTFILE").is_some(),
        );
        let command = bash.and_then(|bash| {
            env.extend(bash.env);
            bash.command
        });
        return SpawnIntegration { env, command };
    }
    let command = powershell_command(&shell_name, shell_program, &program, args);
    SpawnIntegration { env, command }
}

/// The program the PTY will spawn: the configured one, else the same
/// resolution the spawn itself performs (`$SHELL`, then the passwd
/// entry, on unix; `powershell` on Windows).
fn resolved_shell(shell_program: Option<&str>) -> String {
    match shell_program {
        Some(program) if !program.is_empty() => program.to_string(),
        #[cfg(not(target_os = "windows"))]
        _ => teletypewriter::default_shell_program(),
        #[cfg(target_os = "windows")]
        _ => String::from("powershell"),
    }
}

/// The shell's identity from its program path: basename with both
/// separator flavors (a Windows path can carry `\`), lowercased,
/// `.exe` dropped, so `C:\W\pwsh.exe` and `/usr/bin/pwsh` compare
/// equal.
fn shell_display_name(program: &str) -> String {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = name.to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// The environment that makes `shell_name` load the scripts under
/// `dir`. Pure so the mapping is testable without touching the real
/// process environment or cache directory.
fn env_pairs(
    shell_name: &str,
    dir: &Path,
    current_zdotdir: Option<String>,
    current_xdg_data_dirs: Option<String>,
) -> Vec<(String, String)> {
    match shell_name {
        "zsh" => {
            let mut envs = Vec::new();
            if let Some(old) = current_zdotdir {
                envs.push(("RIO_ZSH_ZDOTDIR".to_string(), old));
            }
            envs.push((
                "ZDOTDIR".to_string(),
                dir.join("zsh").to_string_lossy().to_string(),
            ));
            envs
        }
        "fish" => {
            let data_dir = dir.join("data").to_string_lossy().to_string();
            // The original value rides along (empty means "was unset")
            // so the script can RESTORE it after loading: without the
            // restore, every process the pane ever starts inherits the
            // rio-version-specific prepend.
            let (restore, dirs) = match current_xdg_data_dirs {
                Some(existing) if !existing.is_empty() => {
                    let dirs = format!("{data_dir}:{existing}");
                    (existing, dirs)
                }
                // The XDG spec default applies when the variable is
                // unset; spell it out so prepending does not hide it.
                _ => (
                    String::new(),
                    format!("{data_dir}:/usr/local/share:/usr/share"),
                ),
            };
            vec![
                ("RIO_FISH_XDG_DATA_DIRS".to_string(), restore),
                ("XDG_DATA_DIRS".to_string(), dirs),
            ]
        }
        _ => Vec::new(),
    }
}

/// Rewrites a PowerShell spawn (powershell.exe or pwsh, any platform)
/// so the shell loads rio's integration script AFTER the user's
/// profile ran. Only a bare spawn is rewritten: configured args change
/// what the command line means, so they win over integration. The
/// returned program keeps an unconfigured shell unconfigured on unix,
/// so the platform's default-shell handling (macOS `login(1)`) still
/// wraps the spawn and only the args ride through it; Windows names
/// the platform default explicitly because its PTY drops args when no
/// program is given.
fn powershell_command(
    shell_name: &str,
    configured_program: Option<&str>,
    resolved_program: &str,
    args: &[String],
) -> Option<(Option<String>, Vec<String>)> {
    if shell_name != "powershell" && shell_name != "pwsh" {
        return None;
    }
    if !args.is_empty() {
        tracing::info!("shell integration skipped: PowerShell spawn has configured args");
        return None;
    }
    #[cfg(target_os = "windows")]
    let program = Some(resolved_program.to_string());
    #[cfg(not(target_os = "windows"))]
    let program = {
        let _ = resolved_program;
        configured_program.map(str::to_string)
    };
    Some((program, powershell_args()))
}

/// macOS's /bin/bash (3.2) reads `~/.bashrc` even with `--posix` and
/// never `ENV`, so the rewrite would leave it in POSIX mode with rio's
/// variables in its environment.
#[cfg(unix)]
fn is_apple_system_bash(program: &str) -> bool {
    cfg!(target_os = "macos") && program == "/bin/bash"
}

/// Rewrites a bash spawn to load rio's script: `--posix` ahead of the
/// user's arguments, and `ENV` naming the script, which bash reads in
/// POSIX mode in place of its usual startup files. The script leaves
/// POSIX mode and reads those files itself, so what the arguments asked
/// for travels to it in the environment: `--norc` and `--noprofile` in
/// `RIO_BASH_INJECT`, an `--rcfile` in `RIO_BASH_RCFILE`, a user `ENV`
/// in `RIO_BASH_ENV`, and in `RIO_BASH_HISTFILE` that HISTFILE was
/// unset (POSIX mode defaults it to `~/.sh_history`).
///
/// Only an interactive shell is rewritten, and only when every argument
/// is understood: a script, `-c`, or bash already in POSIX mode would
/// change meaning, so anything else leaves the spawn as configured. The
/// program stays as configured, so an unconfigured shell keeps the
/// platform's default-shell handling (macOS `login(1)`), which passes
/// the arguments through.
#[cfg(unix)]
fn bash_integration(
    configured_program: Option<&str>,
    args: &[String],
    dir: &Path,
    current_env: Option<String>,
    histfile_set: bool,
) -> Option<SpawnIntegration> {
    let mut argv = vec!["--posix".to_string()];
    let mut flags = String::from("1");
    let mut rcfile = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--login" => argv.push(arg.clone()),
            "--norc" | "--noprofile" => {
                flags.push(' ');
                flags.push_str(arg);
            }
            "--rcfile" | "--init-file" => rcfile = Some(iter.next()?.clone()),
            // `-l`, `-i`, `-il`: login and interactive, nothing else.
            short
                if short.len() > 1
                    && short.starts_with('-')
                    && short[1..].chars().all(|c| c == 'l' || c == 'i') =>
            {
                argv.push(arg.clone())
            }
            _ => {
                tracing::info!(
                    "shell integration skipped: bash argument {arg:?} is not one it supports"
                );
                return None;
            }
        }
    }

    let script = dir.join("bash").join("rio.bash");
    let mut env = vec![
        ("ENV".to_string(), script.to_string_lossy().into_owned()),
        ("RIO_BASH_INJECT".to_string(), flags),
    ];
    if let Some(old) = current_env {
        env.push(("RIO_BASH_ENV".to_string(), old));
    }
    if let Some(rcfile) = rcfile {
        env.push(("RIO_BASH_RCFILE".to_string(), rcfile));
    }
    if !histfile_set {
        env.push(("RIO_BASH_HISTFILE".to_string(), "1".to_string()));
    }
    Some(SpawnIntegration {
        env,
        command: Some((configured_program.map(str::to_string), argv)),
    })
}

/// `-NoExit -EncodedCommand <base64 of the UTF-16LE script>`: the
/// script travels inline, so no file is dot-sourced (script FILES are
/// what the default Windows execution policy blocks) and no quoting
/// can break. Encoded per call: this runs once per PowerShell pane,
/// where microseconds of base64 vanish next to the process spawn.
fn powershell_args() -> Vec<String> {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    let utf16le: Vec<u8> = POWERSHELL_INTEGRATION
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    vec![
        "-NoExit".to_string(),
        "-EncodedCommand".to_string(),
        B64.encode(utf16le),
    ]
}

/// The on-disk script directory, materialized once per process. Keyed
/// by rio's version so upgrades write fresh scripts and downgrades
/// never read newer ones.
fn integration_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = dirs::cache_dir()?
            .join("rio")
            .join(format!("shell-integration-{}", env!("CARGO_PKG_VERSION")));
        if let Err(err) = materialize(&base) {
            tracing::warn!("shell integration scripts not written: {err}");
            return None;
        }
        Some(base)
    })
    .as_deref()
}

/// Write the embedded scripts under `base`. Rewrites only files whose
/// content differs, so concurrent rio processes racing here write the
/// same bytes and the result is valid either way.
fn materialize(base: &Path) -> std::io::Result<()> {
    let zsh = base.join("zsh");
    std::fs::create_dir_all(&zsh)?;
    write_if_changed(&zsh.join(".zshenv"), ZSH_ZSHENV)?;
    write_if_changed(&zsh.join("rio-integration.zsh"), ZSH_INTEGRATION)?;

    let fish = base.join("data").join("fish").join("vendor_conf.d");
    std::fs::create_dir_all(&fish)?;
    write_if_changed(&fish.join("rio.fish"), FISH_INTEGRATION)?;

    let bash = base.join("bash");
    std::fs::create_dir_all(&bash)?;
    write_if_changed(&bash.join("rio.bash"), BASH_INTEGRATION)?;

    let powershell = base.join("powershell");
    std::fs::create_dir_all(&powershell)?;
    write_if_changed(&powershell.join("rio.ps1"), POWERSHELL_INTEGRATION)?;
    Ok(())
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path)
        .map(|current| current == content)
        .unwrap_or(false)
    {
        return Ok(());
    }
    std::fs::write(path, content)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn env_pairs_per_shell() {
        let dir = Path::new("/cache/rio/shell-integration-1.0.0");
        // The join separator differs per platform; compare against the
        // same join the implementation performs.
        let zsh_dir = dir.join("zsh").to_string_lossy().to_string();
        let data_dir = dir.join("data").to_string_lossy().to_string();

        let zsh = env_pairs("zsh", dir, None, None);
        assert_eq!(zsh, vec![("ZDOTDIR".to_string(), zsh_dir.clone())]);

        // A user ZDOTDIR is preserved for the .zshenv chain to restore.
        let zsh = env_pairs("zsh", dir, Some("/home/u/.config/zsh".into()), None);
        assert_eq!(
            zsh[0],
            (
                "RIO_ZSH_ZDOTDIR".to_string(),
                "/home/u/.config/zsh".to_string()
            )
        );
        assert_eq!(zsh[1], ("ZDOTDIR".to_string(), zsh_dir));

        // A user XDG_DATA_DIRS is preserved for rio.fish to restore.
        let fish = env_pairs("fish", dir, None, Some("/usr/share".into()));
        assert_eq!(
            fish,
            vec![
                (
                    "RIO_FISH_XDG_DATA_DIRS".to_string(),
                    "/usr/share".to_string()
                ),
                (
                    "XDG_DATA_DIRS".to_string(),
                    format!("{data_dir}:/usr/share")
                ),
            ]
        );

        // Unset XDG_DATA_DIRS keeps the spec default visible, and the
        // empty restore value tells the script to unset it again.
        let fish = env_pairs("fish", dir, None, None);
        assert_eq!(
            fish[0],
            ("RIO_FISH_XDG_DATA_DIRS".to_string(), String::new())
        );
        assert!(fish[1].1.ends_with(":/usr/local/share:/usr/share"));

        // Shells without an environment-only hook are untouched.
        assert!(env_pairs("bash", dir, None, None).is_empty());
        assert!(env_pairs("powershell", dir, None, None).is_empty());
        assert!(env_pairs("nu", dir, None, None).is_empty());
        assert!(env_pairs("", dir, None, None).is_empty());
    }

    #[test]
    fn shell_names_normalize_across_platforms() {
        assert_eq!(shell_display_name("/usr/local/bin/fish"), "fish");
        assert_eq!(shell_display_name("zsh"), "zsh");
        assert_eq!(
            shell_display_name("C:\\Program Files\\PowerShell\\7\\pwsh.exe"),
            "pwsh"
        );
        assert_eq!(
            shell_display_name(
                "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
            ),
            "powershell"
        );
        assert_eq!(shell_display_name("PWSH.EXE"), "pwsh");
    }

    #[test]
    fn powershell_invocation_carries_the_script_inline() {
        use base64::engine::general_purpose::STANDARD as B64;
        use base64::Engine as _;

        let args = powershell_args();
        assert_eq!(args[0], "-NoExit");
        assert_eq!(args[1], "-EncodedCommand");

        // The payload decodes back to the exact script, UTF-16LE.
        let bytes = B64.decode(&args[2]).unwrap();
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), POWERSHELL_INTEGRATION);
    }

    #[test]
    fn powershell_command_scope() {
        // Configured args always win over integration.
        assert!(
            powershell_command("pwsh", Some("pwsh"), "pwsh", &["-NoLogo".into()])
                .is_none()
        );
        // Non-PowerShell shells are untouched.
        assert!(powershell_command("zsh", Some("zsh"), "zsh", &[]).is_none());

        let (program, args) =
            powershell_command("pwsh", Some("pwsh"), "pwsh", &[]).unwrap();
        assert_eq!(program.as_deref(), Some("pwsh"));
        assert_eq!(args[1], "-EncodedCommand");
    }

    /// The materialized scripts plus a user ZDOTDIR holding only the
    /// given `.zshrc`, which keeps the developer's own zsh config out
    /// of a test. Removed on drop, so a failed assertion leaves
    /// nothing behind.
    #[cfg(unix)]
    struct ZshFixture {
        base: PathBuf,
        user_zdotdir: PathBuf,
    }

    #[cfg(unix)]
    impl ZshFixture {
        fn new(tag: &str, rc: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("rio-si-zsh-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            materialize(&base).unwrap();
            let user_zdotdir = base.join("user-config");
            std::fs::create_dir_all(&user_zdotdir).unwrap();
            std::fs::write(user_zdotdir.join(".zshrc"), rc).unwrap();
            Self { base, user_zdotdir }
        }

        /// The pane's environment for zsh: the integration redirect
        /// with the user ZDOTDIR preserved.
        fn env(&self) -> Vec<(String, String)> {
            env_pairs(
                "zsh",
                &self.base,
                Some(self.user_zdotdir.to_string_lossy().into_owned()),
                None,
            )
        }
    }

    #[cfg(unix)]
    impl Drop for ZshFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// `zsh -i` without the system-wide rc files, whose hooks (macOS
    /// adds one per terminal program) would change what the test sees.
    #[cfg(unix)]
    const ZSH_ARGS: [&str; 3] = ["-i", "-o", "NO_GLOBAL_RCS"];

    /// Drives a real interactive zsh over a pipe against the
    /// materialized scripts, with `rc` as the user's `.zshrc`, and
    /// returns `(stdout, stderr)`. Commands arrive on the pipe, so zsh
    /// prompts without zle: the prompt goes to stderr and the hooks'
    /// marks to stdout. `None` where zsh is not installed; any other
    /// spawn failure is a test failure.
    #[cfg(unix)]
    fn run_zsh(tag: &str, rc: &str, input: &[u8]) -> Option<(String, String)> {
        use std::io::Write as _;
        use std::process::Stdio;

        let fixture = ZshFixture::new(tag, rc);
        let mut child = match std::process::Command::new("zsh")
            .args(ZSH_ARGS)
            .envs(fixture.env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("spawning zsh: {e}"),
        };
        let _ = child.stdin.take().unwrap().write_all(input);
        let output = child.wait_with_output().unwrap();
        Some((
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    /// Every OSC 133 mark in `text`, without its terminator.
    #[cfg(unix)]
    fn osc_133_marks(text: &str) -> Vec<&str> {
        text.match_indices("\x1b]133;")
            .map(|(start, _)| {
                let rest = &text[start..];
                // BEL or an ESC-started ST ends it; the leading ESC
                // is the mark's own.
                let end = rest[1..]
                    .find(['\x07', '\x1b'].as_slice())
                    .map_or(rest.len(), |end| end + 1);
                &rest[..end]
            })
            .collect()
    }

    /// The pane setup (ZDOTDIR redirect plus preserved user ZDOTDIR)
    /// must end with the integration loaded, the cwd reported, and
    /// every command bracketed by OSC 133 `C` and `D` with its status.
    /// Skips silently where zsh is not installed.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_marks_prompts_and_commands() {
        // A success, a failure, an empty line, then exit.
        let Some((stdout, stderr)) = run_zsh("plain", "", b"true\nfalse\n\nexit\n")
        else {
            return;
        };

        assert!(
            stdout.contains("\x1b]7;kitty-shell-cwd://"),
            "no OSC 7 in zsh output; stdout: {stdout:?}, stderr: {stderr:?}"
        );

        // `C` before each command runs and `D` with its status before
        // the next prompt; the empty line closes with no status, and
        // `exit` leaves its `C` open.
        assert_eq!(
            osc_133_marks(&stdout),
            [
                "\x1b]133;C",
                "\x1b]133;D;0",
                "\x1b]133;C",
                "\x1b]133;D;1",
                "\x1b]133;D",
                "\x1b]133;C",
            ],
            "stdout: {stdout:?}, stderr: {stderr:?}"
        );

        // With no other hook, the prompt itself carries `A` and `B`
        // from the first one on, so a redraw repeats them.
        let prompts = stderr.matches("\x1b]133;A\x07").count();
        assert_eq!(prompts, 4, "stderr: {stderr:?}");
        assert_eq!(stderr.matches("\x1b]133;B\x07").count(), 4);
    }

    /// A prompt theme that sets a two-line PS1 from its own precmd
    /// hook, loaded from `.zshrc` after the integration: its PS1 is
    /// the one that gets marked, with the second line as a
    /// continuation, and both prompts are handed back clean to
    /// commands and hooks, never marked twice. The first prompt is
    /// marked with a bare `A`, since the theme sets PS1 after the
    /// integration's first run.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_marks_a_theme_prompt_once() {
        let rc = "autoload -Uz add-zsh-hook\n\
                  theme_precmd() { PS1=$'L1\\nL2 %# ' }\n\
                  add-zsh-hook precmd theme_precmd\n";
        let input = b":\n:\n\nprint -r -- \"AT_CMD ${(q)PS1} ${(q)PS2}\"\nexit\n";
        let Some((stdout, stderr)) = run_zsh("theme", rc, input) else {
            return;
        };

        // The command sees the theme's own PS1 and the default PS2.
        assert!(
            stdout.contains("AT_CMD L1$'\\n'L2\\ %\\#\\  %_\\>\\ \n"),
            "prompts not clean at command time; stdout: {stdout:?}"
        );

        // Five prompts: the first with a bare `A` (no `B`), the other
        // four marked in PS1 with one `A`, one continuation and one
        // `B` each.
        assert_eq!(
            osc_133_marks(&stdout)
                .iter()
                .filter(|mark| mark.ends_with(";A"))
                .count(),
            1,
            "stdout: {stdout:?}"
        );
        let marked: Vec<&str> = osc_133_marks(&stderr);
        assert_eq!(
            marked,
            ["\x1b]133;A", "\x1b]133;P;k=s", "\x1b]133;B"].repeat(4),
            "stderr: {stderr:?}"
        );
    }

    /// A prompt ending in a lone `%` renders without it, marked or
    /// not; and the `C` mark comes before whatever other preexec
    /// hooks print, which see the clean prompt.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_drops_a_lone_percent_and_marks_before_preexec_hooks() {
        let rc = "autoload -Uz add-zsh-hook\n\
                  PS1='x%'\n\
                  other_preexec() { print -r -- \"PRE:$PS1\" }\n\
                  add-zsh-hook preexec other_preexec\n";
        let Some((stdout, stderr)) = run_zsh("percent", rc, b":\nexit\n") else {
            return;
        };

        assert!(
            stderr.contains("\x07x\x1b]133;B\x07"),
            "lone percent kept or mark lost; stderr: {stderr:?}"
        );
        assert!(!stderr.contains("x%"), "stderr: {stderr:?}");

        let c = stdout.find("\x1b]133;C\x07").expect("no C mark");
        let pre = stdout.find("PRE:").expect("no preexec hook output");
        assert!(c < pre, "C after the hook's output; stdout: {stdout:?}");
        assert!(stdout.contains("PRE:x%\n"), "stdout: {stdout:?}");
    }

    /// Same, for fish, via its `vendor_conf.d` loading from
    /// `XDG_DATA_DIRS`, which the script must then RESTORE so the
    /// prepend never leaks to child processes. Skips silently where
    /// fish is not installed (no CI runner ships it today, so this
    /// mainly guards local changes to the fish script).
    #[cfg(unix)]
    #[test]
    fn fish_integration_emits_a_cwd_report_and_restores_env() {
        let base =
            std::env::temp_dir().join(format!("rio-si-fish-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        materialize(&base).unwrap();
        // An empty config home keeps the developer's own fish config
        // out of the test.
        let config_home = base.join("empty-config-home");
        std::fs::create_dir_all(&config_home).unwrap();

        let Ok(output) = std::process::Command::new("fish")
            .args(["-ic", "echo RIO_XDG=$XDG_DATA_DIRS"])
            .env("XDG_DATA_DIRS", base.join("data"))
            .env("RIO_FISH_XDG_DATA_DIRS", "/usr/share")
            .env("XDG_CONFIG_HOME", &config_home)
            .output()
        else {
            return;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("\x1b]7;kitty-shell-cwd://"),
            "no OSC 7 in fish output; stdout: {stdout:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("RIO_XDG=/usr/share"),
            "XDG_DATA_DIRS not restored; stdout: {stdout:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A hook that edits PS1 in place rather than setting it, the way
    /// a venv or conda prefix does. On a prompt with no command before
    /// it (Enter on an empty line) no preexec ran, so the hook sees
    /// the marked PS1 and wraps the marks; they must still come out,
    /// and the hook's prefix must stay, once.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_unmarks_a_prompt_a_hook_edited() {
        let rc = "autoload -Uz add-zsh-hook\n\
                  venvish() { [[ $PS1 == '(v) '* ]] || PS1=\"(v) $PS1\" }\n\
                  add-zsh-hook precmd venvish\n";
        let Some((stdout, stderr)) = run_zsh("venv", rc, b":\n\n\n:\nexit\n") else {
            return;
        };

        // Five prompts: a bare `A` for the first, then one `A` and one
        // `B` in each of the other four, never doubled.
        assert_eq!(
            osc_133_marks(&stdout)
                .iter()
                .filter(|mark| mark.ends_with(";A"))
                .count(),
            1,
            "stdout: {stdout:?}"
        );
        assert_eq!(
            osc_133_marks(&stderr),
            ["\x1b]133;A", "\x1b]133;B"].repeat(4),
            "stderr: {stderr:?}"
        );
        assert_eq!(stderr.matches("(v) ").count(), 5, "stderr: {stderr:?}");
        assert!(!stderr.contains("(v) (v)"), "stderr: {stderr:?}");
    }

    /// The whole path, as a pane runs it: zsh on a real PTY (so zle is
    /// active and the prompt is drawn the way a user sees it) with the
    /// integration environment, its output fed through rio's own
    /// parser, which must report each command once with its status.
    /// Skips silently where zsh is not installed.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_reports_finished_commands_through_the_parser() {
        use crate::ansi::CursorShape;
        use crate::crosswords::{Crosswords, CrosswordsSize};
        use crate::event::{EventListener, RioEvent, WindowId};
        use crate::performer::handler::Processor;
        use std::cell::RefCell;
        use std::io::{Read as _, Write as _};
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        #[derive(Clone, Default)]
        struct Finished(Rc<RefCell<Vec<Option<i32>>>>);
        impl EventListener for Finished {
            fn send_event(&self, event: RioEvent, _: WindowId) {
                if let RioEvent::CommandFinished { exit_status, .. } = event {
                    self.0.borrow_mut().push(exit_status);
                }
            }
        }

        let fixture = ZshFixture::new("pty", "");
        let mut env = fixture.env();
        env.push(("TERM".to_string(), "xterm-256color".to_string()));

        let mut pty = match teletypewriter::create_pty_with_spawn(
            Some("zsh"),
            ZSH_ARGS.iter().map(|arg| arg.to_string()).collect(),
            &Some(fixture.base.to_string_lossy().into_owned()),
            Some(env),
            80,
            24,
            800,
            480,
        ) {
            Ok(pty) => pty,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("spawning zsh on a pty: {e}"),
        };

        let finished = Finished::default();
        let mut term = Crosswords::new(
            CrosswordsSize::new(80, 24),
            CursorShape::Block,
            finished.clone(),
            WindowId::from(0),
            0,
            100,
        );
        let mut parser = Processor::default();

        // Typed ahead: zle takes them one line at a time.
        pty.write_all(b"true\rfalse\rexit\r").unwrap();

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut buf = [0u8; 4096];
        let mut transcript = Vec::new();
        while Instant::now() < deadline && finished.0.borrow().len() < 2 {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    transcript.extend_from_slice(&buf[..n]);
                    parser.advance(&mut term, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        drop(pty);
        assert_eq!(
            *finished.0.borrow(),
            [Some(0), Some(1)],
            "transcript: {:?}",
            String::from_utf8_lossy(&transcript)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_integration_rewrites_only_what_it_understands() {
        let dir = Path::new("/cache/rio/shell-integration-1.0.0");
        let script = dir
            .join("bash")
            .join("rio.bash")
            .to_string_lossy()
            .into_owned();
        let args = |list: &[&str]| -> Vec<String> {
            list.iter().map(|arg| arg.to_string()).collect()
        };
        let get = |env: &[(String, String)], key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value.clone())
        };

        // Rio's default on Linux: a login shell, the program left
        // unconfigured so the platform still resolves it.
        let SpawnIntegration {
            env,
            command: Some((program, argv)),
        } = bash_integration(None, &args(&["--login"]), dir, None, false).unwrap()
        else {
            panic!("no command");
        };
        assert_eq!(program, None);
        assert_eq!(argv, ["--posix", "--login"]);
        assert_eq!(get(&env, "ENV").as_deref(), Some(script.as_str()));
        assert_eq!(get(&env, "RIO_BASH_INJECT").as_deref(), Some("1"));
        assert_eq!(get(&env, "RIO_BASH_HISTFILE").as_deref(), Some("1"));
        assert_eq!(get(&env, "RIO_BASH_ENV"), None);

        // Startup-file flags go to the script, which does the reading;
        // a user ENV and HISTFILE are kept for it to restore.
        let SpawnIntegration {
            env,
            command: Some((program, argv)),
        } = bash_integration(
            Some("/bin/bash"),
            &args(&["-il", "--norc", "--noprofile", "--rcfile", "/x/rc"]),
            dir,
            Some("/home/u/.envrc".into()),
            true,
        )
        .unwrap()
        else {
            panic!("no command");
        };
        assert_eq!(program.as_deref(), Some("/bin/bash"));
        assert_eq!(argv, ["--posix", "-il"]);
        assert_eq!(
            get(&env, "RIO_BASH_INJECT").as_deref(),
            Some("1 --norc --noprofile")
        );
        assert_eq!(get(&env, "RIO_BASH_RCFILE").as_deref(), Some("/x/rc"));
        assert_eq!(get(&env, "RIO_BASH_ENV").as_deref(), Some("/home/u/.envrc"));
        assert_eq!(get(&env, "RIO_BASH_HISTFILE"), None);

        assert_eq!(is_apple_system_bash("/bin/bash"), cfg!(target_os = "macos"));
        assert!(!is_apple_system_bash("/opt/homebrew/bin/bash"));

        // Anything that would change what the shell runs, or a flag the
        // script can't stand in for, leaves the spawn as configured.
        for unsupported in [
            &["-c", "echo hi"][..],
            &["-lc", "echo hi"],
            &["--posix"],
            &["script.sh"],
            &["-s"],
            &["--rcfile"],
            &["-o", "vi"],
        ] {
            assert!(
                bash_integration(None, &args(unsupported), dir, None, false).is_none(),
                "{unsupported:?}"
            );
        }
    }

    /// The materialized scripts plus a fake HOME holding `files`, so the
    /// developer's own bash config stays out of a test. Removed on drop.
    #[cfg(unix)]
    struct BashFixture {
        base: PathBuf,
        home: PathBuf,
    }

    #[cfg(unix)]
    impl BashFixture {
        fn new(tag: &str, files: &[(&str, &str)]) -> Self {
            let base = std::env::temp_dir()
                .join(format!("rio-si-bash-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            materialize(&base).unwrap();
            let home = base.join("home");
            std::fs::create_dir_all(&home).unwrap();
            for (name, content) in files {
                std::fs::write(home.join(name), content).unwrap();
            }
            Self { base, home }
        }

        /// The spawn rio would make for `args`: rewritten argv and env.
        fn spawn(&self, args: &[&str]) -> (Vec<String>, Vec<(String, String)>) {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            let SpawnIntegration {
                mut env,
                command: Some((_, argv)),
            } = bash_integration(Some("bash"), &args, &self.base, None, false).unwrap()
            else {
                panic!("no command");
            };
            env.push(("HOME".to_string(), self.home.to_string_lossy().into_owned()));
            (argv, env)
        }
    }

    #[cfg(unix)]
    impl Drop for BashFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// Runs bash as rio would spawn it with `args`, commands on a pipe
    /// (so prompts and PS0 go to stderr, the prompt hooks' marks to
    /// stdout), and returns `(stdout, stderr)`. `None` where bash is not
    /// installed.
    #[cfg(unix)]
    fn run_bash(
        fixture: &BashFixture,
        args: &[&str],
        input: &[u8],
    ) -> Option<(String, String)> {
        use std::io::Write as _;
        use std::process::Stdio;

        let bash = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join("bash"))
            .find(|path| path.is_file())?;
        if is_apple_system_bash(&bash.to_string_lossy()) {
            return None;
        }
        let (argv, env) = fixture.spawn(args);
        let mut child = match std::process::Command::new(&bash)
            .args(argv)
            .env_remove("ENV")
            .env_remove("HISTFILE")
            .env_remove("PROMPT_COMMAND")
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("spawning bash: {e}"),
        };
        let _ = child.stdin.take().unwrap().write_all(input);
        let output = child.wait_with_output().unwrap();
        Some((
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    /// A login shell, as rio spawns one on Linux: the script must leave
    /// POSIX mode with nothing of it left behind, read the user's
    /// profile, take its plumbing out of the environment, report the
    /// directory, close each command with its status, and hand that
    /// status on to the user's own prompt command.
    #[cfg(unix)]
    #[test]
    fn bash_integration_loads_the_profile_and_marks_commands() {
        let profile = "RIO_TEST_PROFILE=loaded\n\
                       PROMPT_COMMAND='echo \"USER_PC=$?\"'\n";
        let fixture = BashFixture::new("login", &[(".bash_profile", profile)]);
        let input = b"echo \"STATE profile=$RIO_TEST_PROFILE \
                      posix=$(shopt -qo posix && echo on || echo off) \
                      errexit=$(shopt -q inherit_errexit && echo on || echo off) \
                      histfile=${HISTFILE##*/} env=${ENV-unset} \
                      inject=${RIO_BASH_INJECT-unset}\"\n\
                      false\ntrue\nexit\n";
        let Some((stdout, stderr)) = run_bash(&fixture, &["--login", "-i"], input) else {
            return;
        };

        assert!(
            stdout.contains(
                "STATE profile=loaded posix=off errexit=off \
                 histfile=.bash_history env=unset inject=unset"
            ),
            "stdout: {stdout:?}, stderr: {stderr:?}"
        );
        assert!(
            stdout.contains("\x1b]7;kitty-shell-cwd://"),
            "no OSC 7; stdout: {stdout:?}"
        );
        // `false` closes with 1 and the user's hook sees 1; `true` with 0.
        let after_false = stdout.find("\x1b]133;D;1\x07USER_PC=1\n");
        let after_true = stdout.rfind("\x1b]133;D;0\x07USER_PC=0\n");
        assert!(
            matches!((after_false, after_true), (Some(f), Some(t)) if f < t),
            "stdout: {stdout:?}"
        );
    }

    /// Not a login shell: `--rcfile` names the file read instead of
    /// ~/.bashrc, and `--norc` reads none.
    #[cfg(unix)]
    #[test]
    fn bash_integration_honors_rcfile_and_norc() {
        let fixture = BashFixture::new(
            "rc",
            &[
                (".bashrc", "RIO_TEST_RC=bashrc\n"),
                ("other-rc", "RIO_TEST_RC=other\n"),
            ],
        );
        let input = b"echo \"RC=${RIO_TEST_RC-none}\"\nexit\n";
        let other = fixture.home.join("other-rc").to_string_lossy().into_owned();

        let Some((stdout, _)) = run_bash(&fixture, &["-i"], input) else {
            return;
        };
        assert!(stdout.contains("RC=bashrc\n"), "stdout: {stdout:?}");

        let (stdout, _) = run_bash(&fixture, &["-i", "--rcfile", &other], input).unwrap();
        assert!(stdout.contains("RC=other\n"), "stdout: {stdout:?}");

        let (stdout, _) = run_bash(&fixture, &["-i", "--norc"], input).unwrap();
        assert!(stdout.contains("RC=none\n"), "stdout: {stdout:?}");
        // Still integrated without any rc file.
        assert!(
            stdout.contains("\x1b]7;kitty-shell-cwd://"),
            "stdout: {stdout:?}"
        );
    }

    /// The whole path, as a pane runs it: bash on a real PTY with the
    /// integration, its output fed through rio's parser, which must
    /// report each command once with its status. Commands are marked
    /// from bash 4.4 (PS0); older bash, macOS's /bin/bash among them,
    /// skips this. Skips silently where bash is not installed.
    #[cfg(unix)]
    #[test]
    fn bash_integration_reports_finished_commands_through_the_parser() {
        use crate::ansi::CursorShape;
        use crate::crosswords::{Crosswords, CrosswordsSize};
        use crate::event::{EventListener, RioEvent, WindowId};
        use crate::performer::handler::Processor;
        use std::cell::RefCell;
        use std::io::{Read as _, Write as _};
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        let Ok(version) = std::process::Command::new("bash")
            .args(["-c", "echo $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1]))"])
            .output()
        else {
            return;
        };
        let version: u32 = String::from_utf8_lossy(&version.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        if version < 404 {
            return;
        }

        #[derive(Clone, Default)]
        struct Finished(Rc<RefCell<Vec<Option<i32>>>>);
        impl EventListener for Finished {
            fn send_event(&self, event: RioEvent, _: WindowId) {
                if let RioEvent::CommandFinished { exit_status, .. } = event {
                    self.0.borrow_mut().push(exit_status);
                }
            }
        }

        let fixture = BashFixture::new("pty", &[]);
        let (argv, mut env) = fixture.spawn(&["-i"]);
        env.push(("TERM".to_string(), "xterm-256color".to_string()));
        env.push(("PROMPT_COMMAND".to_string(), String::new()));

        let mut pty = match teletypewriter::create_pty_with_spawn(
            Some("bash"),
            argv,
            &Some(fixture.base.to_string_lossy().into_owned()),
            Some(env),
            80,
            24,
            800,
            480,
        ) {
            Ok(pty) => pty,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("spawning bash on a pty: {e}"),
        };

        let finished = Finished::default();
        let mut term = Crosswords::new(
            CrosswordsSize::new(80, 24),
            CursorShape::Block,
            finished.clone(),
            WindowId::from(0),
            0,
            100,
        );
        let mut parser = Processor::default();

        // Typed ahead: readline takes them one line at a time.
        pty.write_all(b"false\rtrue\rexit\r").unwrap();

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut buf = [0u8; 4096];
        let mut transcript = Vec::new();
        while Instant::now() < deadline && finished.0.borrow().len() < 2 {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    transcript.extend_from_slice(&buf[..n]);
                    parser.advance(&mut term, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        drop(pty);
        assert_eq!(
            *finished.0.borrow(),
            [Some(1), Some(0)],
            "transcript: {:?}",
            String::from_utf8_lossy(&transcript)
        );
    }

    #[test]
    fn materialize_writes_scripts_idempotently() {
        let base = std::env::temp_dir()
            .join(format!("rio-shell-integration-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        materialize(&base).unwrap();
        let zshenv = base.join("zsh").join(".zshenv");
        let fish = base
            .join("data")
            .join("fish")
            .join("vendor_conf.d")
            .join("rio.fish");
        assert_eq!(std::fs::read_to_string(&zshenv).unwrap(), ZSH_ZSHENV);
        assert!(base.join("zsh").join("rio-integration.zsh").exists());
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), FISH_INTEGRATION);
        assert!(base.join("powershell").join("rio.ps1").exists());
        assert_eq!(
            std::fs::read_to_string(base.join("bash").join("rio.bash")).unwrap(),
            BASH_INTEGRATION
        );

        // A second run over existing content is a no-op, not an error.
        materialize(&base).unwrap();
        assert_eq!(std::fs::read_to_string(&zshenv).unwrap(), ZSH_ZSHENV);

        let _ = std::fs::remove_dir_all(&base);
    }
}
