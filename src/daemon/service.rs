//! `git land run --install` / `--uninstall`: the runner as a user service,
//! so it survives logouts and restarts.
//!
//! | Platform | File | Loaded with |
//! |---|---|---|
//! | macOS (launchd) | `~/Library/LaunchAgents/<label>.plist` | `launchctl bootstrap gui/<uid> <file>` |
//! | Linux (systemd) | `~/.config/systemd/user/<unit>.service` (`$XDG_CONFIG_HOME` respected) | `systemctl --user enable --now <unit>.service` |
//!
//! One service per repository: label and unit name end in a hash of the
//! repository's common git directory, so every worktree of a repository
//! installs (and replaces) the same file, and two repositories never
//! share one. The service runs `<absolute path of this binary> run` in
//! the repository's main checkout, restarts it when it fails, and gets a
//! `PATH` that holds the directories where `git`, `docker`, `act` and
//! `gh` were found at install time (service managers start programs with
//! a minimal `PATH`).
//!
//! The file contents come from the pure functions [`launchd_plist`] and
//! [`systemd_unit`] of a [`ServiceSpec`].
//!
//! # Environment (for tests and unusual setups)
//!
//! - `GIT_LAND_SERVICE_DIR`: write the file into this directory instead
//!   of the user's service directory. Implies "do not load": a service
//!   manager only looks in its own directories.
//! - `GIT_LAND_SERVICE_NO_LOAD=1`: write (or remove) the file but do not
//!   call `launchctl` / `systemctl`.
//! - `GIT_LAND_SERVICE_KIND=launchd|systemd`: which kind of file to
//!   write, instead of the platform's. Only together with
//!   `GIT_LAND_SERVICE_DIR`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::context::Context;
use crate::error::{one_line, Error, Result};

pub const ENV_SERVICE_DIR: &str = "GIT_LAND_SERVICE_DIR";
pub const ENV_NO_LOAD: &str = "GIT_LAND_SERVICE_NO_LOAD";
pub const ENV_SERVICE_KIND: &str = "GIT_LAND_SERVICE_KIND";

/// Directories every service gets at the end of its `PATH`.
const STANDARD_PATH: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// Which service manager a file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Launchd,
    Systemd,
}

impl Kind {
    /// The service manager of the platform the binary was built for.
    pub fn native() -> Kind {
        if cfg!(target_os = "macos") {
            Kind::Launchd
        } else {
            Kind::Systemd
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Launchd => "launchd",
            Kind::Systemd => "systemd",
        }
    }
}

/// Everything a service file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    /// launchd label, e.g. `com.git-land.myrepo.1a2b3c4d5e6f`.
    pub label: String,
    /// systemd unit name without `.service`, e.g. `git-land-1a2b3c4d5e6f`.
    pub unit: String,
    /// Human-readable description.
    pub description: String,
    /// Absolute path of the binary.
    pub program: PathBuf,
    /// Its arguments (`run`).
    pub args: Vec<String>,
    /// The repository checkout the runner works in.
    pub working_dir: PathBuf,
    /// Where the service manager sends stdout and stderr.
    pub stdout: PathBuf,
    pub stderr: PathBuf,
    /// Value of `PATH`.
    pub path_env: String,
}

impl ServiceSpec {
    /// The spec for the repository of `ctx`, with this binary and the
    /// tools found on the current `PATH`.
    pub fn for_repo(ctx: &Context) -> Result<ServiceSpec> {
        let program = std::env::current_exe()
            .map_err(|err| Error::io("cannot find the path of the git-land binary", err))?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let tools = [
            PathBuf::from("git"),
            PathBuf::from("docker"),
            ctx.act_binary(),
            ctx.gh_binary(),
        ];
        Ok(ServiceSpec::new(
            &ctx.repo.common_dir,
            &main_checkout(ctx),
            &ctx.state().logs_dir(),
            &program,
            &path_env(&tools, &std::env::split_paths(&path).collect::<Vec<_>>()),
        ))
    }

    /// The spec from its parts; pure.
    pub fn new(
        common_dir: &Path,
        working_dir: &Path,
        logs_dir: &Path,
        program: &Path,
        path_env: &str,
    ) -> ServiceSpec {
        let hash = repo_hash(common_dir);
        let name = working_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let slug = slug(&name);
        ServiceSpec {
            label: if slug.is_empty() {
                format!("com.git-land.{hash}")
            } else {
                format!("com.git-land.{slug}.{hash}")
            },
            unit: format!("git-land-{hash}"),
            description: format!("git-land runner for {}", working_dir.display()),
            program: program.to_path_buf(),
            args: vec!["run".to_string()],
            working_dir: working_dir.to_path_buf(),
            stdout: logs_dir.join("runner.stdout.log"),
            stderr: logs_dir.join("runner.stderr.log"),
            path_env: path_env.to_string(),
        }
    }

    /// File name of the service file.
    pub fn file_name(&self, kind: Kind) -> String {
        match kind {
            Kind::Launchd => format!("{}.plist", self.label),
            Kind::Systemd => format!("{}.service", self.unit),
        }
    }

    /// The file's content.
    pub fn render(&self, kind: Kind) -> String {
        match kind {
            Kind::Launchd => launchd_plist(self),
            Kind::Systemd => systemd_unit(self),
        }
    }
}

/// The checkout a service works in: the main checkout when the repository
/// has one (a linked worktree may be removed at any time), else the
/// worktree the command was started in.
fn main_checkout(ctx: &Context) -> PathBuf {
    let common = &ctx.repo.common_dir;
    match (common.file_name(), common.parent()) {
        (Some(name), Some(parent)) if name == ".git" && parent.is_dir() => parent.to_path_buf(),
        _ => ctx.repo.worktree_root.clone(),
    }
}

/// Twelve hex digits that identify a repository by the path of its common
/// git directory (FNV-1a; stable across versions and platforms).
pub fn repo_hash(common_dir: &Path) -> String {
    let hash = common_dir
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("{:012x}", hash & 0xffff_ffff_ffff)
}

/// A directory name as part of a launchd label: lowercase letters, digits
/// and single dashes.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').chars().take(40).collect()
}

/// The `PATH` for the service: the directory of every tool (found on
/// `search` when it is a bare name, its own directory when it is a path),
/// then the standard directories. Each directory once, in that order.
/// Directories that contain a `:` cannot be part of a `PATH` and are left
/// out.
pub fn path_env(tools: &[PathBuf], search: &[PathBuf]) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if dir.is_absolute() && !dir.to_string_lossy().contains(':') && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    for tool in tools {
        if tool.components().count() > 1 {
            if let Some(parent) = tool.parent() {
                push(parent.to_path_buf());
            }
        } else if let Some(dir) = search.iter().find(|dir| dir.join(tool).is_file()) {
            push(dir.clone());
        }
    }
    for dir in STANDARD_PATH {
        push(PathBuf::from(dir));
    }
    dirs.iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

fn xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// The launchd user agent: started at login (`RunAtLoad`), restarted
/// whenever it ends with an error or is killed (`KeepAlive` /
/// `SuccessfulExit = false`; a runner that was asked to stop exits 0 and
/// stays stopped), at most every 30 seconds. It gets 60 seconds to stop
/// before launchd kills it (the runner ends a running `act` cleanly
/// first).
pub fn launchd_plist(spec: &ServiceSpec) -> String {
    let path = |path: &Path| xml(&path.to_string_lossy());
    let mut arguments = format!("        <string>{}</string>\n", path(&spec.program));
    for arg in &spec.args {
        arguments.push_str(&format!("        <string>{}</string>\n", xml(arg)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>WorkingDirectory</key>
    <string>{working_dir}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>ExitTimeOut</key>
    <integer>60</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
</dict>
</plist>
"#,
        label = xml(&spec.label),
        working_dir = path(&spec.working_dir),
        path_env = xml(&spec.path_env),
        stdout = path(&spec.stdout),
        stderr = path(&spec.stderr),
    )
}

/// A value inside double quotes in a systemd unit: `\` and `"` escaped
/// for the quoting, `%` doubled (specifiers) and, in `ExecStart` only
/// (`exec`), `$` doubled (variable expansion).
fn systemd_quoted(text: &str, exec: bool) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' if exec => quoted.push_str("$$"),
            '\n' => quoted.push_str("\\n"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// A path as the whole value of a setting that takes one path
/// (`WorkingDirectory=`, `StandardOutput=append:`): spaces are fine
/// there, only specifiers need escaping.
fn systemd_path(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

/// The systemd user unit: restarted when it fails (`Restart=on-failure`),
/// enabled for `default.target`.
pub fn systemd_unit(spec: &ServiceSpec) -> String {
    let mut exec = systemd_quoted(&spec.program.to_string_lossy(), true);
    for arg in &spec.args {
        exec.push(' ');
        exec.push_str(&systemd_quoted(arg, true));
    }
    format!(
        "[Unit]\n\
         Description={description}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         WorkingDirectory={working_dir}\n\
         Environment={path_env}\n\
         Restart=on-failure\n\
         RestartSec=30\n\
         TimeoutStopSec=60\n\
         StandardOutput=append:{stdout}\n\
         StandardError=append:{stderr}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        description = spec.description.replace('%', "%%").replace('\n', " "),
        working_dir = systemd_path(&spec.working_dir),
        path_env = systemd_quoted(&format!("PATH={}", spec.path_env), false),
        stdout = systemd_path(&spec.stdout),
        stderr = systemd_path(&spec.stderr),
    )
}

/// Where and how to install, decided from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: Kind,
    pub dir: PathBuf,
    /// Call `launchctl` / `systemctl` after writing or before removing.
    pub load: bool,
}

impl Target {
    pub fn from_env() -> Result<Target> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let custom_dir = var(ENV_SERVICE_DIR).map(PathBuf::from);
        let kind = match (var(ENV_SERVICE_KIND), &custom_dir) {
            (None, _) => Kind::native(),
            (Some(_), None) => {
                return Err(Error::other(format!(
                    "{ENV_SERVICE_KIND} only works together with {ENV_SERVICE_DIR}"
                )))
            }
            (Some(kind), Some(_)) => match kind.to_string_lossy().as_ref() {
                "launchd" => Kind::Launchd,
                "systemd" => Kind::Systemd,
                other => {
                    return Err(Error::other(format!(
                        "invalid {ENV_SERVICE_KIND} value `{other}`: expected launchd or systemd"
                    )))
                }
            },
        };
        let no_load = var(ENV_NO_LOAD).is_some_and(|value| value != "0");
        let load = custom_dir.is_none() && !no_load;
        let dir = match custom_dir {
            Some(dir) => dir,
            None => default_dir(kind)?,
        };
        Ok(Target { kind, dir, load })
    }
}

fn default_dir(kind: Kind) -> Result<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = || var("HOME").ok_or_else(|| Error::other("HOME is not set"));
    Ok(match kind {
        Kind::Launchd => home()?.join("Library").join("LaunchAgents"),
        Kind::Systemd => match var("XDG_CONFIG_HOME") {
            Some(config) => config.join("systemd").join("user"),
            None => home()?.join(".config").join("systemd").join("user"),
        },
    })
}

/// The commands a person types to start and stop the service by hand.
pub fn load_command(spec: &ServiceSpec, kind: Kind, file: &Path) -> String {
    match kind {
        Kind::Launchd => format!(
            "launchctl bootstrap gui/$(id -u) {}",
            shell_quote(&file.to_string_lossy())
        ),
        Kind::Systemd => format!(
            "systemctl --user daemon-reload && systemctl --user enable --now {}.service",
            spec.unit
        ),
    }
}

pub fn unload_command(spec: &ServiceSpec, kind: Kind) -> String {
    match kind {
        Kind::Launchd => format!("launchctl bootout gui/$(id -u)/{}", spec.label),
        Kind::Systemd => format!("systemctl --user disable --now {}.service", spec.unit),
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `git land run --install`.
pub fn install(ctx: &Context) -> Result<()> {
    let spec = ServiceSpec::for_repo(ctx)?;
    let target = Target::from_env()?;
    // The service manager opens the output files itself and does not
    // create their directory.
    ctx.state().ensure()?;
    std::fs::create_dir_all(&target.dir).map_err(|err| Error::path("create", &target.dir, err))?;
    let file = target.dir.join(spec.file_name(target.kind));
    let content = spec.render(target.kind);
    let unchanged = std::fs::read_to_string(&file).is_ok_and(|old| old == content);
    if !unchanged {
        let tmp = target.dir.join(format!(
            ".{}.{}.tmp",
            spec.file_name(target.kind),
            std::process::id()
        ));
        std::fs::write(&tmp, &content).map_err(|err| Error::path("write", &tmp, err))?;
        std::fs::rename(&tmp, &file).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            Error::path("write", &file, err)
        })?;
    }
    println!(
        "service: {} ({})",
        file.display(),
        if unchanged { "unchanged" } else { "written" }
    );
    println!(
        "log:     {}",
        ctx.state().logs_dir().join(super::log::FILE_NAME).display()
    );
    let load = load_command(&spec, target.kind, &file);
    let unload = unload_command(&spec, target.kind);
    if target.load {
        match target.kind {
            Kind::Launchd => {
                let domain = format!("gui/{}", user_id()?);
                // Replace a loaded older version; "not loaded" is fine.
                let _ = manager(
                    "launchctl",
                    &["bootout", &format!("{domain}/{}", spec.label)],
                );
                manager(
                    "launchctl",
                    &["bootstrap", &domain, &file.to_string_lossy()],
                )?;
            }
            Kind::Systemd => {
                manager("systemctl", &["--user", "daemon-reload"])?;
                let unit = format!("{}.service", spec.unit);
                manager("systemctl", &["--user", "enable", &unit])?;
                manager("systemctl", &["--user", "restart", &unit])?;
            }
        }
        println!("loaded:  the runner is started now and at every login");
    } else {
        println!("not loaded. Start it with:");
        println!("  {load}");
    }
    println!("stop it with:");
    println!("  {unload}");
    println!("remove it with:");
    println!("  git land run --uninstall");
    Ok(())
}

/// `git land run --uninstall`.
pub fn uninstall(ctx: &Context) -> Result<()> {
    let spec = ServiceSpec::for_repo(ctx)?;
    let target = Target::from_env()?;
    let file = target.dir.join(spec.file_name(target.kind));
    if target.load {
        // Stopping what is not loaded fails; that is fine.
        let _ = match target.kind {
            Kind::Launchd => user_id().and_then(|uid| {
                manager(
                    "launchctl",
                    &["bootout", &format!("gui/{uid}/{}", spec.label)],
                )
            }),
            Kind::Systemd => manager(
                "systemctl",
                &[
                    "--user",
                    "disable",
                    "--now",
                    &format!("{}.service", spec.unit),
                ],
            ),
        };
    }
    match std::fs::remove_file(&file) {
        Ok(()) => println!("service: {} (removed)", file.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            println!("service: {} (not installed)", file.display());
        }
        Err(err) => return Err(Error::path("remove", &file, err)),
    }
    if target.load && target.kind == Kind::Systemd {
        let _ = manager("systemctl", &["--user", "daemon-reload"]);
    }
    if !target.load {
        println!("not unloaded. If it is running, stop it with:");
        println!("  {}", unload_command(&spec, target.kind));
    }
    Ok(())
}

fn user_id() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|err| Error::io("cannot run `id -u`", err))?;
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
        Ok(uid)
    } else {
        Err(Error::other("`id -u` did not print a user id"))
    }
}

fn manager(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| Error::io(format!("cannot run {program}"), err))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::other(format!(
            "`{program} {}` failed: {}",
            args.join(" "),
            one_line(&String::from_utf8_lossy(&output.stderr))
        )))
    }
}
