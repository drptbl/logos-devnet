//! Sessions: throwaway `logosctl` sessions wired to the devnet, so an app (or two agents) can
//! run against it with a funded wallet in two commands.
//!
//! ```text
//! sessions/<name>/logosctl/      the session's LOGOSCTL_CONFIG_DIR: its daemon, modules, data
//! sessions/<name>/wallet/        wallet_config.json pointing at the devnet, and storage.json
//! sessions/<name>/session.json   the modules to load, the account and what it was funded with
//! ```
//!
//! Modules come from the official catalog. `lez_core` is always installed, and the session's
//! wallet is open in its daemon whenever the daemon runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::account::PublicId;
use crate::envfile::{DEV_MODE_VAR, dev_mode_value};
use crate::home::{read_dir_if_present, write_json};
use crate::runtime::{stdout_of, stdout_within};
use crate::wallet_storage;

const LEZ_CORE: &str = "lez_core";
/// The `lez_core` sessions install: 0.8.0 is built on LEZ v0.4.1, and its wallet can use the
/// devnet's sequencer (`force_rpc`) instead of starting one of its own.
const LEZ_CORE_VERSION: &str = "0.8.0";
/// `create_new`'s and `open`'s last argument: the wallet talks to the sequencer its config
/// names, and `lez_core` starts none of its own.
const FORCE_RPC: Arg = Arg::Bool(true);

/// `create_new`'s and `open`'s arguments for the wallet at `config` and `storage`: an empty
/// password, and the sequencer its config names.
fn wallet_args<'a>(config: &'a str, storage: &'a str) -> [Arg<'a>; 4] {
    [Arg::Str(config), Arg::Str(storage), Arg::Str(""), FORCE_RPC]
}

/// How long `stop` waits for a daemon to exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// What a session remembers about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Every module installed, `lez_core` first; `up` loads them again after a restart.
    pub modules: Vec<String>,
    /// The wallet's public account, funded from the faucet.
    pub account: PublicId,
    /// What the account was funded with; `reset` funds it with this again.
    pub funded: u128,
}

/// One session's directory.
#[derive(Debug, Clone)]
pub struct Session {
    pub name: String,
    dir: PathBuf,
}

impl Session {
    pub fn new(sessions_dir: &Path, name: &str) -> Result<Self> {
        check_session_name(name)?;
        Ok(Self {
            name: name.to_owned(),
            dir: sessions_dir.join(name),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn logosctl_dir(&self) -> PathBuf {
        self.dir.join("logosctl")
    }
    pub fn wallet_dir(&self) -> PathBuf {
        self.dir.join("wallet")
    }
    pub fn wallet_config(&self) -> PathBuf {
        self.wallet_dir().join("wallet_config.json")
    }
    pub fn wallet_storage(&self) -> PathBuf {
        self.wallet_dir().join(wallet_storage::STORAGE_FILE)
    }
    fn info_file(&self) -> PathBuf {
        self.dir.join("session.json")
    }

    pub fn exists(&self) -> bool {
        self.dir.exists()
    }

    /// The stored info. Module names are checked again, since they reach logosctl's argv.
    pub fn info(&self) -> Result<SessionInfo> {
        let path = self.info_file();
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("session {} is incomplete: no session.json", self.name))?;
        let info: SessionInfo =
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        info.modules.iter().try_for_each(|m| check_module(m))?;
        Ok(info)
    }

    pub fn save_info(&self, info: &SessionInfo) -> Result<()> {
        write_json(&self.info_file(), &serde_json::to_value(info)?)
    }

    pub fn logosctl(&self) -> Logosctl {
        Logosctl::new(self.logosctl_dir())
    }

    /// The dev mode the session's daemon was last started with.
    fn dev_mode_record(&self) -> PathBuf {
        self.dir.join("dev-mode")
    }

    /// Starts the session's daemon (`ctl`) with the chain's dev mode and `storage`'s config.
    /// One running with the other mode, or with none recorded, is restarted first: it would
    /// make proofs the chain rejects.
    pub fn start_daemon(
        &self,
        ctl: &Logosctl,
        dev_mode: bool,
        storage: &crate::storage::Config,
    ) -> Result<bool> {
        let record = self.dev_mode_record();
        let value = dev_mode_value(dev_mode);
        let recorded = std::fs::read_to_string(&record).ok();
        if recorded.as_deref().map(str::trim) != Some(value) {
            ctl.stop()?;
        }
        let started = ctl.start_with_storage(dev_mode, storage)?;
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(&record, value).with_context(|| format!("writing {}", record.display()))?;
        Ok(started)
    }

    /// Marks the session as on a new chain. `forget_old_chain` clears it.
    pub fn mark_new_chain(&self) -> Result<()> {
        wallet_storage::mark_new_chain(&self.dir)
    }

    /// Makes the session's wallet forget the old chain, if the session is marked as on a new
    /// one.
    pub fn forget_old_chain(&self) -> Result<()> {
        if !wallet_storage::marked_new_chain(&self.dir) {
            return Ok(());
        }
        self.logosctl().forget_chain(&self.wallet_storage())?;
        wallet_storage::clear_new_chain(&self.dir)
    }

    /// What an app needs from the session, by variable name.
    pub fn vars(&self, info: &SessionInfo) -> [(&'static str, String); 5] {
        [
            ("LOGOSCTL_CONFIG_DIR", path_text(&self.logosctl_dir())),
            (
                "LOGOS_DEVNET_WALLET_CONFIG",
                path_text(&self.wallet_config()),
            ),
            (
                "LOGOS_DEVNET_WALLET_STORAGE",
                path_text(&self.wallet_storage()),
            ),
            ("LOGOS_DEVNET_ACCOUNT", info.account.wallet_form()),
            // The form `lez_core` takes.
            ("LOGOS_DEVNET_ACCOUNT_HEX", info.account.hex()),
        ]
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The sessions under `dir`, by name.
pub fn list(dir: &Path) -> Result<Vec<Session>> {
    let mut sessions = Vec::new();
    for entry in read_dir_if_present(dir)?.into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() && check_session_name(&name).is_ok() {
            sessions.push(Session::new(dir, &name)?);
        }
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
}

/// The modules `extra` adds (as `modules_with` takes them) that a session with `have` lacks, in
/// order. A module left out of `extra` is not removed. A session keeps the version it
/// installed: asking for another one is refused, since only a new session takes it. A pin on a
/// module the session installed unpinned, or got through another module, is checked against
/// `installed`, the version its daemon reports, and recorded in `have` when it matches.
pub fn missing_modules(
    have: &mut [String],
    extra: &[String],
    installed: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Vec<String>> {
    let wanted = modules_with(extra)?;
    let mut missing = Vec::new();
    let mut pinned = Vec::new();
    for module in wanted {
        let (name, Some(version)) = split_module(&module) else {
            if !have.iter().any(|h| split_module(h).0 == module) {
                missing.push(module);
            }
            continue;
        };
        let at = have.iter().position(|h| split_module(h).0 == name);
        // Listed unpinned, or brought along by another module: the daemon knows its version.
        let had = match at.and_then(|at| pinned_version(&have[at])) {
            Some(had) => Some(had.to_owned()),
            None => installed(name)?,
        };
        match (at, had) {
            (None, None) => missing.push(module),
            (_, Some(had)) if had != version => bail!(
                "the session has {name} {had}, not {version}: `logos-devnet session rm` it, and \
                 `up` makes it again with {module}"
            ),
            // There at that version through another module: recorded and loaded, and
            // `install` finds nothing to change.
            (None, Some(_)) => missing.push(module),
            (Some(at), Some(_)) => pinned.push((at, module.clone())),
            (Some(_), None) => bail!(
                "the session lists {name}, but its daemon has no {name} package: \
                 `logos-devnet session rm` it, and `up` makes it again with {module}"
            ),
        }
    }
    // Recorded only once every pin checks out, so a refusal changes nothing.
    for (at, module) in pinned {
        have[at] = module;
    }
    Ok(missing)
}

/// The modules a session installs: `lez_core`, then the extras in order, one per name. A
/// version given for a name replaces the one before.
pub fn modules_with(extra: &[String]) -> Result<Vec<String>> {
    let mut modules = vec![LEZ_CORE.to_owned()];
    for module in extra {
        check_module(module)?;
        let (name, version) = split_module(module);
        match modules.iter().position(|m| split_module(m).0 == name) {
            Some(i) if version.is_some() => modules[i] = module.clone(),
            Some(_) => {}
            None => modules.push(module.clone()),
        }
    }
    Ok(modules)
}

/// A module as a session lists it, `name` or `name@version`: its name and the version asked for.
fn split_module(module: &str) -> (&str, Option<&str>) {
    match module.split_once('@') {
        Some((name, version)) => (name, Some(version)),
        None => (module, None),
    }
}

/// The version `install` takes for `module`: the one it names, else `lez_core`'s pin, else the
/// catalog's latest (`None`).
fn pinned_version(module: &str) -> Option<&str> {
    match split_module(module) {
        (_, Some(version)) => Some(version),
        (LEZ_CORE, None) => Some(LEZ_CORE_VERSION),
        _ => None,
    }
}

/// A catalog module, `name` or `name@version`, with a version a package version, so neither
/// can reach logosctl as a flag.
fn check_module(module: &str) -> Result<()> {
    let (name, version) = split_module(module);
    check_module_name(name)?;
    if let Some(version) = version
        && !version_ok(version)
    {
        bail!("not a package version: {module:?}, e.g. chat_module@0.3.0");
    }
    Ok(())
}

/// A catalog module name: letters, digits, `_` and `-`, starting with a letter or digit.
fn check_module_name(name: &str) -> Result<()> {
    let ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        bail!("not a module name: {name:?}");
    }
    Ok(())
}

/// Whether `logosctl` runs from the PATH.
pub fn logosctl_on_path() -> bool {
    Command::new("logosctl")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Session names are lower-case letters, digits and `-`, starting with a letter: they become
/// directory names.
pub fn check_session_name(name: &str) -> Result<()> {
    crate::envfile::check_name("session", name)?;
    // `LOGOS_DEVNET_SESSION_<NAME>_WALLET` and the like would name another session's variables.
    for suffix in ["-wallet", "-account", "-account-hex"] {
        if name.ends_with(suffix) {
            bail!("session names can't end in {suffix}: {name}");
        }
    }
    Ok(())
}

/// The Logos Core CLI for one session directory.
pub struct Logosctl {
    program: PathBuf,
    dir: PathBuf,
}

impl Logosctl {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            program: "logosctl".into(),
            dir,
        }
    }

    /// The daemon's `HOME`, next to its config directory, so modules that keep state in `HOME`
    /// (`storage_module`) keep it per daemon.
    pub fn home(&self) -> PathBuf {
        self.dir.with_file_name("home")
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.env("LOGOSCTL_CONFIG_DIR", &self.dir).arg("--json");
        cmd
    }

    /// Runs logosctl and returns its stdout. Fails when it exits non-zero.
    fn output(&self, args: &[&str]) -> Result<String> {
        self.output_of(self.cmd().args(args))
    }

    /// `output` for a command built from `cmd`.
    fn output_of(&self, cmd: &mut Command) -> Result<String> {
        stdout_of(cmd).map_err(install_hint)
    }

    /// Runs a logosctl command that answers in JSON.
    fn run(&self, args: &[&str]) -> Result<Value> {
        last_json(&self.output(args)?)
    }

    /// Starts the session's daemon and returns once it takes commands. (`daemon start`
    /// answers in plain text even with `--json`.)
    pub fn start(&self, dev_mode: bool) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::create_dir_all(self.home())?;
        if !self.running() {
            // The daemon's modules prove in its process, so it takes the chain's dev mode.
            self.output_of(
                self.cmd()
                    .env(DEV_MODE_VAR, dev_mode_value(dev_mode))
                    .env("HOME", self.home())
                    .args(["daemon", "start", "--detach"]),
            )?;
        }
        Ok(())
    }

    /// `start`, with the daemon's storage node configured by `storage` (see `storage`). A
    /// running daemon restarts when its config differs, or when it has no `HOME` of its own: it
    /// was started before daemons had one, and uses the user's store. The config is written
    /// once it has stopped, so an interrupted restart is done again next time. True when the
    /// daemon started now, so it has no modules or wallet loaded yet.
    pub fn start_with_storage(
        &self,
        dev_mode: bool,
        storage: &crate::storage::Config,
    ) -> Result<bool> {
        let home = self.home();
        let running = self.running();
        if running && (!home.exists() || crate::storage::differs(&home, storage)) {
            self.stop()?;
        }
        let started = !self.running();
        std::fs::create_dir_all(&home)?;
        crate::storage::write(&home, storage)?;
        self.start(dev_mode)?;
        Ok(started)
    }

    /// Stops the session's daemon and waits for it to exit.
    pub fn stop(&self) -> Result<()> {
        if !self.running() {
            return Ok(());
        }
        self.output(&["daemon", "stop"])?;
        let deadline = Instant::now() + STOP_TIMEOUT;
        while self.running() {
            if Instant::now() > deadline {
                bail!(
                    "the session's daemon did not stop within {}s",
                    STOP_TIMEOUT.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    /// Whether the session's daemon answers.
    pub fn running(&self) -> bool {
        self.dir.exists()
            && self
                .cmd()
                .args(["daemon", "status"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }

    /// Installs `modules` from the catalog, unsigned ones included (`lez_core` is unsigned).
    /// Each at the version it names (`name@version`), else `lez_core` at `LEZ_CORE_VERSION` and
    /// the others at the catalog's latest. Each
    /// package a module needs, dependencies included, is downloaded once into `packages` and
    /// installed from there, so the next daemon that needs it doesn't download it again.
    pub fn install(&self, modules: &[String], packages: &Path) -> Result<()> {
        self.run(&["catalog", "refresh"])?;
        std::fs::create_dir_all(packages)
            .with_context(|| format!("creating {}", packages.display()))?;
        for module in modules {
            self.install_one(module, packages)
                .with_context(|| format!("installing {module}"))?;
        }
        Ok(())
    }

    /// Installs what `package install <module>` would, package by package, from `packages`,
    /// leaving alone what the daemon already has at that version.
    fn install_one(&self, module: &str, packages: &Path) -> Result<()> {
        let mut plan = vec!["package", "install", split_module(module).0];
        if let Some(version) = pinned_version(module) {
            plan.extend(["--version", version]);
        }
        plan.push("--dry-run");
        let plan = self.run(&plan)?;
        let changes = plan["changes"]
            .as_array()
            .with_context(|| format!("logosctl planned no changes: {plan}"))?;
        for change in changes {
            let (Some(name), Some(version)) =
                (change["name"].as_str(), change["toVersion"].as_str())
            else {
                continue;
            };
            // Already there at that version. Installed again from a file, it would count as a
            // reinstall, which unloads the modules that depend on it and leaves them so.
            if change["action"] == "installed" {
                continue;
            }
            check_module_name(name)?;
            check_version(version)?;
            self.install_package(name, version, packages)?;
        }
        Ok(())
    }

    /// Installs `name` at `version`, from `<packages>/<name>-<version>.lgx` when it matches the
    /// catalog's SHA-256, else from a new download, which is kept there once it matches. Every
    /// home shares `packages`, so what's installed is this process's own: a hard link to the
    /// kept file, checked after it's made, since another home may rename a file into its place
    /// but never changes one, or the download, in a directory of its own. A package the catalog
    /// gives no SHA-256 for is never kept, since nothing could check it.
    fn install_package(&self, name: &str, version: &str, packages: &Path) -> Result<()> {
        let file_name = format!("{name}-{version}.lgx");
        let kept = packages.join(&file_name);
        let sha256 = self.catalog_sha256(name, version)?;
        let checked = |path: &Path| {
            sha256.as_ref().is_some_and(|wanted| {
                crate::binary::file_sha256(path).is_ok_and(|got| &got == wanted)
            })
        };
        crate::fetch::remove_stale_parts(packages);
        let part = packages.join(crate::fetch::part_name(&file_name));
        std::fs::create_dir_all(&part).with_context(|| format!("creating {}", part.display()))?;
        let mine = part.join(&file_name);
        let installed = (|| {
            let reused = std::fs::hard_link(&kept, &mine).is_ok() && checked(&mine);
            if !reused {
                let _ = std::fs::remove_file(&mine);
                self.run(&[
                    "package",
                    "download",
                    name,
                    "--version",
                    version,
                    "-o",
                    &path_text(&part),
                ])?;
                if sha256.is_some() && !checked(&mine) {
                    bail!("{name} {version} downloaded, but not with the catalog's SHA-256");
                }
            }
            self.run(&["package", "install", &path_text(&mine), "--yes"])?;
            if !reused && sha256.is_some() {
                std::fs::rename(&mine, &kept)
                    .with_context(|| format!("keeping {}", kept.display()))?;
            }
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&part);
        installed
    }

    /// The SHA-256 the catalog gives for `name`'s package at `version`, when it gives one.
    fn catalog_sha256(&self, name: &str, version: &str) -> Result<Option<String>> {
        let shown = self.run(&["package", "show", name])?;
        Ok(shown["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["manifest"]["version"] == version || v["version"] == version)
            .and_then(|v| v["sha256"].as_str())
            .map(str::to_ascii_lowercase))
    }

    /// The version of `module` installed in the daemon, if it is.
    pub fn installed_version(&self, module: &str) -> Result<Option<String>> {
        let listed = self.run(&["package", "ls"])?;
        Ok(listed
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["name"] == module)
            .and_then(|m| m["version"].as_str())
            .map(str::to_owned))
    }

    /// The modules loaded in the daemon, declared or loaded for another one.
    pub fn loaded_modules(&self) -> Result<Vec<String>> {
        let listed = self.run(&["module", "ls"])?;
        Ok(listed
            .as_array()
            .map(|all| {
                all.iter()
                    .filter(|m| m["status"] == "loaded")
                    .filter_map(|m| m["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Loads the `modules` that aren't loaded yet.
    pub fn load(&self, modules: &[String]) -> Result<()> {
        let listed = self.run(&["module", "ls"])?;
        let names = modules.iter().map(|m| split_module(m).0);
        for module in names.filter(|m| !module_loaded(&listed, m)) {
            self.run(&["module", "load", module])
                .with_context(|| format!("loading {module}"))?;
        }
        Ok(())
    }

    /// Calls `method` on `module` with string arguments and returns its result.
    pub fn call(&self, module: &str, method: &str, args: &[&str]) -> Result<Value> {
        let args: Vec<Arg> = args.iter().map(|a| Arg::Str(a)).collect();
        self.call_args(module, method, &args)
    }

    /// `call` with arguments of any type logosctl takes.
    fn call_args(&self, module: &str, method: &str, args: &[Arg]) -> Result<Value> {
        let argv = call_argv(module, method, args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        call_result(self.run(&argv)?, &format!("{module}.{method}"))
    }

    /// `call`, giving up after `timeout`, for a caller that must not hang on a stuck daemon.
    pub fn call_within(
        &self,
        module: &str,
        method: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Value> {
        let args: Vec<Arg> = args.iter().map(|a| Arg::Str(a)).collect();
        let out = stdout_within(self.cmd().args(call_argv(module, method, &args)), timeout)
            .map_err(install_hint)?;
        call_result(last_json(&out)?, &format!("{module}.{method}"))
    }

    /// Whether the daemon answers within `timeout`.
    pub fn answers_within(&self, timeout: Duration) -> bool {
        self.dir.exists() && stdout_within(self.cmd().args(["daemon", "status"]), timeout).is_ok()
    }

    /// Creates the wallet with an empty password, on the sequencer its config names
    /// (`force_rpc`). `create_new` answers with the recovery phrase, so nothing it printed is
    /// passed on, not even on failure.
    pub fn create_wallet(&self, config: &Path, storage: &Path) -> Result<()> {
        let (config, storage) = (path_text(config), path_text(storage));
        let args = wallet_args(&config, &storage);
        self.call_args(LEZ_CORE, "create_new", &args)
            .map(drop)
            .map_err(|_| {
                anyhow!(
                    "lez_core.create_new failed. Its output is left out: it can hold the \
                     wallet's recovery phrase"
                )
            })
    }

    /// Makes the session's wallet (`storage`) forget the chain it synced, for a new one. The
    /// daemon is stopped first: then nothing can write `lez_core`'s copy of the old chain back
    /// over the file, and it starts again with the new chain's settings.
    pub fn forget_chain(&self, storage: &Path) -> Result<()> {
        self.stop()?;
        wallet_storage::forget_chain_in(storage)
    }

    /// Brings a started daemon back to work: `lez_core` loaded and the wallet open first, then
    /// the session's other `modules`, so one that won't load leaves a working wallet.
    pub fn resume(&self, modules: &[String], config: &Path, storage: &Path) -> Result<()> {
        self.load(&[LEZ_CORE.to_owned()])?;
        self.ensure_wallet(config, storage)?;
        self.load(modules)
    }

    /// Makes sure `lez_core` has the session's wallet open on the sequencer its `config` names.
    /// One open there already is left as it is, with whatever an app hasn't saved yet. `open`
    /// fails while a wallet is open, so one open on another sequencer (an old port) is closed
    /// by reloading `lez_core` first.
    pub fn ensure_wallet(&self, config: &Path, storage: &Path) -> Result<()> {
        let sequencer = config_sequencer(config)?;
        let current = self.call(LEZ_CORE, "get_sequencer_addr", &[])?;
        let current = current.as_str().unwrap_or_default();
        if !current.is_empty() {
            if same_url(current, &sequencer) {
                return Ok(());
            }
            self.run(&["module", "reload", LEZ_CORE])?;
        }
        let (config, storage) = (path_text(config), path_text(storage));
        let code = self.call_args(LEZ_CORE, "open", &wallet_args(&config, &storage))?;
        if code != 0 {
            bail!("lez_core could not open the session's wallet (code {code})");
        }
        Ok(())
    }
}

/// The sequencer a wallet's `wallet_config.json` names.
fn config_sequencer(config: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(config).with_context(|| format!("reading {}", config.display()))?;
    let value: Value = serde_json::from_str(&text)?;
    value["sequencer"]["sequencer_addr"]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("{} names no sequencer", config.display()))
}

/// URLs equal but for a trailing `/`: lez_core reports `http://127.0.0.1:3040/`.
fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// `e`, saying to install logosctl when it wasn't found.
fn install_hint(e: anyhow::Error) -> anyhow::Error {
    let missing = e
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound);
    if missing {
        e.context("sessions and the messaging hub need logosctl, the Logos Core CLI, on your PATH")
    } else {
        e
    }
}

/// A package version as the catalog gives it, e.g. `0.5.1`: it reaches logosctl's argv and a
/// file name, so never a flag or a path.
fn check_version(version: &str) -> Result<()> {
    if !version_ok(version) {
        bail!("the catalog gave an odd version: {version}");
    }
    Ok(())
}

fn version_ok(version: &str) -> bool {
    version
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// An argument of a module call, as `logosctl call` takes it: a string with a `str:` prefix, a
/// boolean bare.
#[derive(Debug, Clone, Copy)]
enum Arg<'a> {
    Str(&'a str),
    Bool(bool),
}

/// `logosctl call`'s arguments.
fn call_argv(module: &str, method: &str, args: &[Arg]) -> Vec<String> {
    let mut argv = vec!["call".to_owned(), module.to_owned(), method.to_owned()];
    argv.extend(args.iter().map(|arg| match arg {
        Arg::Str(text) => format!("str:{text}"),
        Arg::Bool(value) => value.to_string(),
    }));
    argv
}

/// Whether `module ls` (`listed`) shows `name` loaded.
fn module_loaded(listed: &Value, name: &str) -> bool {
    listed.as_array().is_some_and(|all| {
        all.iter()
            .any(|m| m["name"] == name && m["status"] == "loaded")
    })
}

/// The last line of `out` that parses as JSON: logosctl may print notices before it.
fn last_json(out: &str) -> Result<Value> {
    out.lines()
        .rev()
        .find_map(|line| serde_json::from_str(line.trim()).ok())
        .with_context(|| format!("logosctl printed no JSON:\n{out}"))
}

/// The `result` of a `logosctl call` reply, or its error.
fn call_result(reply: Value, what: &str) -> Result<Value> {
    if reply["status"] != "ok" {
        let message = reply["message"].as_str().unwrap_or("no message");
        bail!("{what} failed: {message}");
    }
    reply
        .get("result")
        .cloned()
        .with_context(|| format!("{what} returned no result"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::wallet_storage::tests::SYNCED_STORAGE;
    use serde_json::json;

    const ID: &str = "HpavNGFYxjyhLsy171aXsvv146yUeXmRWiho22uvT43d";
    const PHRASE: &str = "amused river fossil";

    /// A logosctl stand-in: records its arguments, one call per line, and answers per `script`.
    pub(crate) fn fake_logosctl(dir: &Path, script: &str) -> Logosctl {
        let program = dir.join("logosctl");
        let source = dir.join("logosctl.sh");
        let log = dir.join("calls.log");
        std::fs::write(
            &source,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n{script}\n", log.display()),
        )
        .unwrap();
        // `install` writes the executable in its own process. Written here, a process another
        // test thread forks in that moment would hold it open for writing, and running it would
        // fail with "Text file busy" on Linux.
        let installed = std::process::Command::new("install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(&program)
            .status()
            .unwrap();
        assert!(installed.success());
        Logosctl {
            program,
            dir: dir.join("session"),
        }
    }

    pub(crate) fn calls(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default()
    }

    /// A logosctl whose lez_core has a wallet open on `open_on` ("" for none), and answers
    /// `open` with `code`.
    fn lez_core_with_wallet(dir: &Path, open_on: &str, code: &str) -> Logosctl {
        fake_logosctl(
            dir,
            &format!(
                r#"case "$2 $4" in
  "call get_sequencer_addr") echo '{{"result":"{open_on}","status":"ok"}}' ;;
  "call open") echo '{{"result":{code},"status":"ok"}}' ;;
  *) echo '{{"status":"ok"}}' ;;
esac"#
            ),
        )
    }

    /// `ensure_wallet` with a wallet config in `dir` that names the devnet on port 3040, and
    /// the calls it made.
    fn ensure(dir: &Path, open_on: &str, code: &str) -> (Result<()>, String) {
        let config = dir.join("c.json");
        std::fs::write(
            &config,
            r#"{"sequencer":{"sequencer_addr":"http://127.0.0.1:3040"}}"#,
        )
        .unwrap();
        let ctl = lez_core_with_wallet(dir, open_on, code);
        let done = ctl.ensure_wallet(&config, Path::new("/w/s.json"));
        (done, calls(dir))
    }

    const ASK: &str = "--json call lez_core get_sequencer_addr\n";

    fn open(dir: &Path) -> String {
        format!(
            "--json call lez_core open str:{} str:/w/s.json str: true\n",
            dir.join("c.json").display()
        )
    }

    #[test]
    fn opens_the_wallet_on_the_sequencer_its_config_names() {
        let dir = tempfile::tempdir().unwrap();
        let (done, calls) = ensure(dir.path(), "", "0");
        done.unwrap();
        // The password is empty, and `force_rpc` goes bare: `str:true` would be a string.
        assert_eq!(calls, format!("{ASK}{}", open(dir.path())));
    }

    #[test]
    fn leaves_a_wallet_open_on_its_sequencer_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        // Opening it again would drop what an app hasn't saved yet.
        let (done, calls) = ensure(dir.path(), "http://127.0.0.1:3040/", "-1");
        done.unwrap();
        assert_eq!(calls, ASK);
    }

    #[test]
    fn reopens_a_wallet_open_on_an_old_port() {
        let dir = tempfile::tempdir().unwrap();
        let (done, calls) = ensure(dir.path(), "http://127.0.0.1:3041/", "0");
        done.unwrap();
        assert_eq!(
            calls,
            format!("{ASK}--json module reload lez_core\n{}", open(dir.path()))
        );
    }

    #[test]
    fn fails_when_lez_core_wont_open_the_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let (done, _) = ensure(dir.path(), "", "-1");
        let err = done.unwrap_err();
        assert!(err.to_string().contains("could not open"), "{err:#}");
    }

    #[test]
    fn creates_the_wallet_on_the_sequencer_its_config_names() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = fake_logosctl(dir.path(), r#"echo '{"result":"phrase","status":"ok"}'"#);
        ctl.create_wallet(Path::new("/w/c.json"), Path::new("/w/s.json"))
            .unwrap();
        assert_eq!(
            calls(dir.path()),
            "--json call lez_core create_new str:/w/c.json str:/w/s.json str: true\n"
        );
    }

    /// A logosctl whose daemon runs until `daemon stop`, and starts again on `daemon start`,
    /// noting the RISC0_DEV_MODE it started with in `started`.
    fn daemon(dir: &Path, running: bool) -> Logosctl {
        std::fs::create_dir_all(dir.join("session")).unwrap();
        let up = dir.join("up");
        if running {
            std::fs::write(&up, "").unwrap();
        }
        fake_logosctl(
            dir,
            &format!(
                r#"case "$2 $3" in
  "daemon status") [ -f '{up}' ] || exit 1; echo '{{"status":"ok"}}' ;;
  "daemon stop") rm -f '{up}' ;;
  "daemon start") echo "$RISC0_DEV_MODE" > '{started}'; echo "$HOME" > '{home}'; touch '{up}' ;;
  *) echo '{{"status":"ok"}}' ;;
esac"#,
                up = up.display(),
                started = dir.join("started").display(),
                home = dir.join("started-home").display(),
            ),
        )
    }

    /// `missing_modules` on a copy of `have`, with `installed` as what the daemon reports:
    /// the modules missing, or the error, and `have` afterwards.
    fn reconcile(
        have: &[&str],
        extra: &[&str],
        installed: Option<&str>,
    ) -> (Result<Vec<String>>, Vec<String>) {
        let mut have: Vec<String> = have.iter().map(|m| (*m).to_owned()).collect();
        let extra: Vec<String> = extra.iter().map(|m| (*m).to_owned()).collect();
        let missing = missing_modules(&mut have, &extra, |_| Ok(installed.map(str::to_owned)));
        (missing, have)
    }

    #[test]
    fn finds_the_modules_a_session_lacks() {
        let have = ["lez_core", "chat_module"];
        let wanted = |extra: &[&str]| reconcile(&have, extra, None).0.unwrap();
        assert!(wanted(&["chat_module"]).is_empty());
        assert_eq!(
            wanted(&["chat_module", "storage_module"]),
            ["storage_module"]
        );
        assert!(wanted(&[]).is_empty(), "a module left out stays installed");
        assert!(reconcile(&have, &["Bad Name"], None).0.is_err());
        assert_eq!(wanted(&["storage_module@1.0.0"]), ["storage_module@1.0.0"]);
    }

    #[test]
    fn a_session_keeps_the_version_it_installed() {
        let have = ["lez_core", "chat_module@0.3.0"];
        let missing = |extra: &str| reconcile(&have, &[extra], None).0;
        assert!(missing("chat_module@0.3.0").unwrap().is_empty());
        assert!(missing("chat_module").unwrap().is_empty());
        assert!(
            missing("lez_core@0.8.0").unwrap().is_empty(),
            "lez_core's pin"
        );
        // Another version would need the session made again: say so, rather than ignore it.
        let err = missing("chat_module@0.4.0").unwrap_err();
        assert!(format!("{err:#}").contains("session rm"), "{err:#}");
    }

    #[test]
    fn a_pin_on_what_a_session_has_through_another_module_asks_the_daemon() {
        // chat_module brought delivery_module 0.3.3 along.
        let have = ["lez_core", "chat_module"];
        let (missing, _) = reconcile(&have, &["delivery_module@0.3.2"], Some("0.3.3"));
        let err = missing.unwrap_err();
        assert!(
            format!("{err:#}").contains("has delivery_module 0.3.3"),
            "{err:#}"
        );
        let (missing, _) = reconcile(&have, &["delivery_module@0.3.3"], Some("0.3.3"));
        assert_eq!(missing.unwrap(), ["delivery_module@0.3.3"]);
    }

    #[test]
    fn a_pin_on_what_a_session_installed_unpinned_asks_the_daemon() {
        let have = ["lez_core", "chat_module"];
        // The version it installed then: the pin is recorded, nothing installs.
        let (missing, after) = reconcile(&have, &["chat_module@0.3.0"], Some("0.3.0"));
        assert!(missing.unwrap().is_empty());
        assert_eq!(after, ["lez_core", "chat_module@0.3.0"]);
        // Another one: refused, and nothing recorded.
        let (missing, after) = reconcile(&have, &["chat_module@0.4.0"], Some("0.3.0"));
        let err = missing.unwrap_err();
        assert!(
            format!("{err:#}").contains("has chat_module 0.3.0"),
            "{err:#}"
        );
        assert_eq!(after, have);
    }

    #[test]
    fn reads_a_module_version_from_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = fake_logosctl(
            dir.path(),
            r#"case "$2 $3" in
  "package ls") echo '[{"name":"lez_core","version":"0.8.0"},{"name":"chat_module","version":"0.3.0"}]' ;;
esac"#,
        );
        assert_eq!(
            ctl.installed_version("chat_module").unwrap().as_deref(),
            Some("0.3.0")
        );
        assert_eq!(ctl.installed_version("storage_module").unwrap(), None);
    }

    #[test]
    fn opens_the_wallet_before_a_module_that_fails_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = fake_logosctl(
            dir.path(),
            r#"case "$2 $3 $4" in
  "module ls ") echo '[{"name":"lez_core","status":"not_loaded"},{"name":"chat_module","status":"not_loaded"}]' ;;
  "module load chat_module") exit 1 ;;
  "call lez_core get_sequencer_addr") echo '{"result":"","status":"ok"}' ;;
  "call lez_core open") echo '{"result":0,"status":"ok"}' ;;
  *) echo '{"status":"ok"}' ;;
esac"#,
        );
        let modules = ["lez_core".to_owned(), "chat_module".to_owned()];
        let config = dir.path().join("c.json");
        std::fs::write(
            &config,
            r#"{"sequencer":{"sequencer_addr":"http://127.0.0.1:3040"}}"#,
        )
        .unwrap();
        let err = ctl
            .resume(&modules, &config, Path::new("/w/s.json"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("chat_module"), "{err:#}");
        let calls = calls(dir.path());
        let opened = calls.find("call lez_core open").expect("the wallet opened");
        let failed = calls.find("module load chat_module").unwrap();
        assert!(opened < failed, "{calls}");
    }

    #[test]
    fn a_daemon_started_in_the_other_mode_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(&dir.path().join("sessions"), "alice").unwrap();
        // Running from before v0.3.0: nothing says how it started.
        let ctl = daemon(dir.path(), true);
        session
            .start_daemon(&ctl, true, &crate::storage::isolated())
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("started")).unwrap(),
            "1\n"
        );
        assert!(calls(dir.path()).contains("daemon stop"));
        // Started in this mode: left running.
        std::fs::remove_file(dir.path().join("calls.log")).unwrap();
        session
            .start_daemon(&ctl, true, &crate::storage::isolated())
            .unwrap();
        assert!(!calls(dir.path()).contains("daemon stop"));
        // The other mode: restarted.
        session
            .start_daemon(&ctl, false, &crate::storage::isolated())
            .unwrap();
        assert!(calls(dir.path()).contains("daemon stop"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("started")).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn a_daemon_gets_a_home_of_its_own_with_an_isolated_storage_config() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = daemon(dir.path(), false);
        ctl.start_with_storage(false, &crate::storage::isolated())
            .unwrap();
        let home = std::fs::read_to_string(dir.path().join("started-home")).unwrap();
        assert_eq!(home.trim(), ctl.home().to_str().unwrap());
        assert!(!crate::storage::differs(
            &ctl.home(),
            &crate::storage::isolated()
        ));
        // Started that way: left running.
        std::fs::remove_file(dir.path().join("calls.log")).unwrap();
        ctl.start_with_storage(false, &crate::storage::isolated())
            .unwrap();
        assert!(!calls(dir.path()).contains("daemon stop"));
    }

    #[test]
    fn a_daemon_from_before_daemons_had_a_home_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        // Running from before daemons had a HOME of their own: storage in the user's.
        let ctl = daemon(dir.path(), true);
        assert!(!ctl.home().exists());
        ctl.start_with_storage(false, &crate::storage::isolated())
            .unwrap();
        assert!(calls(dir.path()).contains("daemon stop"));
        let home = std::fs::read_to_string(dir.path().join("started-home")).unwrap();
        assert_eq!(home.trim(), ctl.home().to_str().unwrap());
    }

    #[test]
    fn a_daemon_whose_storage_config_changed_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = daemon(dir.path(), false);
        ctl.start_with_storage(false, &crate::storage::isolated())
            .unwrap();
        std::fs::remove_file(dir.path().join("calls.log")).unwrap();
        ctl.start_with_storage(false, &crate::storage::hub(4040))
            .unwrap();
        assert!(calls(dir.path()).contains("daemon stop"));
    }

    #[test]
    fn a_daemon_starts_with_the_devnets_dev_mode() {
        let dir = tempfile::tempdir().unwrap();
        daemon(dir.path(), false).start(true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("started")).unwrap(),
            "1\n"
        );
        let dir = tempfile::tempdir().unwrap();
        daemon(dir.path(), false).start(false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("started")).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn a_new_chain_stops_the_daemon_before_forgetting_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("s.json");
        std::fs::write(&storage, SYNCED_STORAGE).unwrap();
        daemon(dir.path(), true).forget_chain(&storage).unwrap();
        // Stopped, so nothing can reopen the wallet, and it restarts with the new chain's
        // settings.
        assert_eq!(
            calls(dir.path()),
            "--json daemon status\n\
             --json daemon stop\n\
             --json daemon status\n"
        );
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&storage).unwrap()).unwrap();
        assert_eq!(stored["last_synced_block"], 0);
    }

    #[test]
    fn a_new_chain_forgets_the_old_one_in_a_stopped_session_too() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("s.json");
        std::fs::write(&storage, SYNCED_STORAGE).unwrap();
        // No session directory: its daemon doesn't run, so nothing is asked of logosctl.
        let ctl = lez_core_with_wallet(dir.path(), "", "0");
        ctl.forget_chain(&storage).unwrap();
        assert_eq!(calls(dir.path()), "");
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&storage).unwrap()).unwrap();
        assert_eq!(stored["last_synced_block"], 0);
        // A wallet lez_core hasn't written yet has nothing to forget.
        let missing = dir.path().join("none.json");
        ctl.forget_chain(&missing).unwrap();
        assert!(!missing.exists());
    }

    #[test]
    fn a_marked_session_forgets_the_old_chain_once() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path(), "alice").unwrap();
        std::fs::create_dir_all(session.wallet_dir()).unwrap();
        let storage = session.wallet_storage();
        let synced_to = |path: &Path| -> Value {
            serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap()
                ["last_synced_block"]
                .clone()
        };
        std::fs::write(&storage, SYNCED_STORAGE).unwrap();
        std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Not marked: nothing changes.
        session.forget_old_chain().unwrap();
        assert_eq!(synced_to(&storage), 42);
        // Marked: forgotten, with the file's permissions kept, and the mark cleared.
        session.mark_new_chain().unwrap();
        session.forget_old_chain().unwrap();
        assert_eq!(synced_to(&storage), 0);
        let mode = std::fs::metadata(&storage).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!crate::wallet_storage::marked_new_chain(session.dir()));
        assert!(!storage.with_extension("json.new").exists());
        // Once only: a later sync on the new chain stays.
        std::fs::write(&storage, SYNCED_STORAGE).unwrap();
        session.forget_old_chain().unwrap();
        assert_eq!(synced_to(&storage), 42);
    }

    #[test]
    fn a_failed_wallet_creation_never_shows_the_recovery_phrase() {
        let dir = tempfile::tempdir().unwrap();
        // Prints the phrase, then fails.
        let ctl = fake_logosctl(dir.path(), &format!("echo '{PHRASE}'\nexit 3"));
        let err = ctl
            .create_wallet(Path::new("/w/c.json"), Path::new("/w/s.json"))
            .unwrap_err();
        assert!(!format!("{err:#}").contains(PHRASE), "{err:#}");
        // Answers with the phrase in a non-ok reply.
        let ctl = fake_logosctl(
            dir.path(),
            &format!(r#"echo '{{"status":"error","message":"{PHRASE}"}}'"#),
        );
        let err = ctl
            .create_wallet(Path::new("/w/c.json"), Path::new("/w/s.json"))
            .unwrap_err();
        assert!(!format!("{err:#}").contains(PHRASE), "{err:#}");
    }

    #[test]
    fn loads_only_modules_that_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = fake_logosctl(
            dir.path(),
            r#"case "$2 $3" in
  "module ls") echo '[{"name":"lez_core","status":"loaded"},{"name":"chat_module","status":"not_loaded"}]' ;;
  *) echo '{"status":"ok"}' ;;
esac"#,
        );
        ctl.load(&["lez_core".into(), "chat_module".into()])
            .unwrap();
        assert_eq!(
            calls(dir.path()),
            "--json module ls\n--json module load chat_module\n"
        );
    }

    #[test]
    fn says_when_logosctl_is_missing() {
        let ctl = Logosctl {
            program: "/nonexistent/logosctl".into(),
            dir: "/tmp/x".into(),
        };
        let err = ctl.run(&["module", "ls"]).unwrap_err();
        assert!(format!("{err:#}").contains("need logosctl"), "{err:#}");
    }

    #[test]
    fn checks_session_names() {
        assert!(check_session_name("alice").is_ok());
        assert!(check_session_name("agent-2").is_ok());
        for bad in ["", "Alice", "2nd", "a b", "../x", "a/b", &"a".repeat(49)] {
            assert!(check_session_name(bad).is_err(), "{bad:?}");
        }
        for clash in ["alice-wallet", "alice-account", "alice-account-hex"] {
            assert!(check_session_name(clash).is_err(), "{clash}");
        }
    }

    #[test]
    fn always_installs_lez_core_first_and_once() {
        let modules = modules_with(&[
            "chat_module".into(),
            "lez_core".into(),
            "chat_module".into(),
        ])
        .unwrap();
        assert_eq!(modules, ["lez_core", "chat_module"]);
        assert!(modules_with(&["bad name".into()]).is_err());
        assert!(modules_with(&["--yes".into()]).is_err(), "never a flag");
    }

    #[test]
    fn takes_a_module_at_a_version() {
        let modules = modules_with(&["chat_module@0.2.0".into(), "lez_core@0.5.2".into()]).unwrap();
        assert_eq!(modules, ["lez_core@0.5.2", "chat_module@0.2.0"]);
        for bad in [
            "chat_module@",
            "chat_module@--yes",
            "@0.2.0",
            "chat_module@0.2/0",
        ] {
            assert!(modules_with(&[bad.into()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn installs_a_module_at_its_version_and_loads_it_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = package_manager(dir.path(), None);
        ctl.install(&["chat_module@0.3.0".into()], &dir.path().join("packages"))
            .unwrap();
        ctl.load(&["chat_module@0.3.0".into()]).unwrap();
        let log = calls(dir.path());
        assert!(
            log.contains("--json package install chat_module --version 0.3.0 --dry-run\n"),
            "{log}"
        );
        assert!(log.contains("module load chat_module\n"), "{log}");
    }

    /// A logosctl whose catalog plans `lez_core` alone and `chat_module` with
    /// `delivery_module`, lists each package's SHA-256 as that of `<name>-<version>`, and
    /// whose downloads write `download` into the package file, by default what the catalog
    /// lists.
    fn package_manager(dir: &Path, download: Option<&str>) -> Logosctl {
        let packages = [
            ("lez_core", "0.8.0"),
            ("chat_module", "0.3.0"),
            ("delivery_module", "0.3.3"),
        ];
        let shows: String = packages
            .iter()
            .map(|(name, version)| {
                let sha = crate::binary::sha256_hex(format!("{name}-{version}").as_bytes());
                format!(
                    "  \"package show {name}\") echo '{{\"versions\":[{{\"manifest\":{{\"version\":\"{version}\"}},\"sha256\":\"{sha}\"}}]}}' ;;\n"
                )
            })
            .collect();
        let content = download.map_or("$4-$6".to_owned(), str::to_owned);
        fake_logosctl(
            dir,
            &format!(
                r#"case "$2 $3 $4" in
  "package install lez_core") echo '{{"changes":[{{"name":"lez_core","toVersion":"0.8.0"}}]}}' ;;
  "package install chat_module") echo '{{"changes":[{{"name":"chat_module","toVersion":"0.3.0"}},{{"name":"delivery_module","toVersion":"0.3.3"}}]}}' ;;
{shows}  "package download "*) printf '%s' "{content}" > "$8/$4-$6.lgx"; echo '{{"status":"ok"}}' ;;
  *) echo '{{"status":"ok"}}' ;;
esac"#
            ),
        )
    }

    #[test]
    fn pins_lez_core_to_the_one_built_on_the_devnets_lez() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = package_manager(dir.path(), None);
        ctl.install(&["lez_core".into()], &dir.path().join("packages"))
            .unwrap();
        let log = calls(dir.path());
        assert!(
            log.contains("--json package install lez_core --version 0.8.0 --dry-run\n"),
            "{log}"
        );
        assert!(
            log.contains("package download lez_core --version 0.8.0 -o"),
            "{log}"
        );
    }

    #[test]
    fn downloads_each_package_once_for_every_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        let modules = ["lez_core".to_owned(), "chat_module".to_owned()];
        package_manager(dir.path(), None)
            .install(&modules, &packages)
            .unwrap();
        let first = calls(dir.path());
        assert_eq!(first.matches("package download").count(), 3, "{first}");
        for package in [
            "lez_core-0.8.0",
            "chat_module-0.3.0",
            "delivery_module-0.3.3",
        ] {
            let file = packages.join(format!("{package}.lgx"));
            assert!(file.exists(), "{package} is kept");
            let mine = format!("/{package}.lgx --yes");
            assert!(
                first.contains(&format!("package install {}/.part-", packages.display()))
                    && first.contains(&mine),
                "installed from this process's own copy: {first}"
            );
        }
        // Another daemon, the same devnet: everything comes from the files.
        std::fs::remove_file(dir.path().join("calls.log")).unwrap();
        package_manager(dir.path(), None)
            .install(&modules, &packages)
            .unwrap();
        let second = calls(dir.path());
        assert!(!second.contains("package download"), "{second}");
        assert_eq!(second.matches(".lgx --yes").count(), 3, "{second}");
    }

    #[test]
    fn downloads_again_a_package_that_doesnt_match_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        // Left half-written by an interrupted run.
        std::fs::write(packages.join("lez_core-0.8.0.lgx"), "lez_c").unwrap();
        package_manager(dir.path(), None)
            .install(&["lez_core".into()], &packages)
            .unwrap();
        assert!(calls(dir.path()).contains("package download lez_core"));
        assert_eq!(
            std::fs::read_to_string(packages.join("lez_core-0.8.0.lgx")).unwrap(),
            "lez_core-0.8.0"
        );
    }

    #[test]
    fn keeps_no_download_that_doesnt_match_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        let err = package_manager(dir.path(), Some("tampered"))
            .install(&["lez_core".into()], &packages)
            .unwrap_err();
        assert!(format!("{err:#}").contains("catalog's SHA-256"), "{err:#}");
        assert_eq!(
            std::fs::read_dir(&packages).unwrap().count(),
            0,
            "nothing kept"
        );
    }

    #[test]
    fn installs_a_package_the_catalog_gives_no_sha256_for_from_its_own_download() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        // Another home put it in the shared directory, and nothing can check it.
        let planted = packages.join("lez_core-0.8.0.lgx");
        std::fs::write(&planted, "planted").unwrap();
        // A download a crashed process left a day ago.
        let left = packages.join(".part-1-lez_core-0.8.0.lgx");
        std::fs::create_dir(&left).unwrap();
        let day_ago = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
        std::fs::File::open(&left)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        let ctl = fake_logosctl(
            dir.path(),
            r#"case "$2 $3 $4" in
  "package install lez_core") echo '{"changes":[{"name":"lez_core","toVersion":"0.8.0"}]}' ;;
  "package show lez_core") echo '{"versions":[{"manifest":{"version":"0.8.0"}}]}' ;;
  "package download "*) printf fresh > "$8/$4-$6.lgx"; echo '{"status":"ok"}' ;;
  *) echo '{"status":"ok"}' ;;
esac"#,
        );
        ctl.install(&["lez_core".into()], &packages).unwrap();
        let log = calls(dir.path());
        assert!(log.contains("package download lez_core"), "{log}");
        assert!(
            log.contains(&format!("package install {}/.part-", packages.display())),
            "installed from its own download: {log}"
        );
        assert!(
            !log.contains(&format!("install {} ", planted.display())),
            "{log}"
        );
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "planted");
        assert!(!left.exists(), "the crash's download is cleaned up");
        let parts = std::fs::read_dir(&packages).unwrap().count();
        assert_eq!(parts, 1, "nothing of this download is kept");
    }

    #[test]
    fn leaves_alone_what_a_daemon_already_has() {
        let dir = tempfile::tempdir().unwrap();
        let sha = crate::binary::sha256_hex(b"chat_module-0.3.0");
        let ctl = fake_logosctl(
            dir.path(),
            &format!(
                r#"case "$2 $3 $4" in
  "package install chat_module") echo '{{"changes":[{{"name":"delivery_module","action":"installed","toVersion":"0.3.3"}},{{"name":"chat_module","action":"install","toVersion":"0.3.0"}}]}}' ;;
  "package show chat_module") echo '{{"versions":[{{"manifest":{{"version":"0.3.0"}},"sha256":"{sha}"}}]}}' ;;
  "package download "*) printf '%s' "$4-$6" > "$8/$4-$6.lgx"; echo '{{"status":"ok"}}' ;;
  *) echo '{{"status":"ok"}}' ;;
esac"#
            ),
        );
        ctl.install(&["chat_module".into()], &dir.path().join("packages"))
            .unwrap();
        let log = calls(dir.path());
        // Installing it again from a file would unload what depends on it, e.g. chat_module.
        assert!(!log.contains("delivery_module"), "{log}");
        assert!(log.contains("chat_module-0.3.0.lgx --yes"), "{log}");
    }

    #[test]
    fn takes_only_plain_versions() {
        assert!(check_version("0.8.0").is_ok());
        assert!(check_version("1.0.0-rc1+build").is_ok());
        for odd in ["", "-x", "../x", "1/2", "0.5 1"] {
            assert!(check_version(odd).is_err(), "{odd}");
        }
    }

    #[test]
    fn refuses_a_flag_smuggled_into_session_json() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path(), "alice").unwrap();
        std::fs::create_dir_all(session.dir()).unwrap();
        let text = format!(r#"{{"modules":["lez_core","--force"],"account":"{ID}","funded":1}}"#);
        std::fs::write(session.info_file(), text).unwrap();
        assert!(session.info().is_err());
    }

    #[test]
    fn reads_call_results_and_errors() {
        // As logosctl --json printed them.
        let ok = json!({"method":"create_account_public","module":"lez_core","result":"c098","status":"ok"});
        assert_eq!(call_result(ok, "x").unwrap(), json!("c098"));
        let err = json!({"code":"MODULE_NOT_LOADED","message":"Module 'lez_core' is not loaded.","status":"error"});
        assert!(
            call_result(err, "x")
                .unwrap_err()
                .to_string()
                .contains("not loaded")
        );
    }

    #[test]
    fn takes_the_last_json_line() {
        let out = "warning: unsigned package\n{\"success\":true}\n";
        assert_eq!(last_json(out).unwrap(), json!({"success": true}));
        assert!(last_json("no json here").is_err());
    }

    #[test]
    fn vars_name_what_an_app_needs() {
        let session = Session::new(Path::new("/h/it's here/sessions"), "alice").unwrap();
        let info = SessionInfo {
            modules: vec!["lez_core".into()],
            account: PublicId::parse(ID).unwrap(),
            funded: 1,
        };
        let vars = session.vars(&info);
        assert_eq!(
            vars[0],
            (
                "LOGOSCTL_CONFIG_DIR",
                "/h/it's here/sessions/alice/logosctl".into()
            )
        );
        assert_eq!(vars[3], ("LOGOS_DEVNET_ACCOUNT", format!("Public/{ID}")));
        assert!(vars[2].1.ends_with("wallet/storage.json"));
        assert_eq!(
            vars[4],
            ("LOGOS_DEVNET_ACCOUNT_HEX", info.account.hex()),
            "what lez_core takes"
        );
    }

    #[test]
    fn lists_sessions_by_name_and_skips_strays() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bob", "alice", "Not-A-Session"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("stray-file"), "").unwrap();
        let names: Vec<_> = list(dir.path())
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["alice", "bob"]);
        assert!(list(&dir.path().join("missing")).unwrap().is_empty());
    }

    #[test]
    fn session_info_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path(), "alice").unwrap();
        std::fs::create_dir_all(session.dir()).unwrap();
        let info = SessionInfo {
            modules: vec!["lez_core".into(), "chat_module".into()],
            account: PublicId::parse(ID).unwrap(),
            funded: 5_000_000,
        };
        session.save_info(&info).unwrap();
        assert_eq!(session.info().unwrap(), info);
    }
}
