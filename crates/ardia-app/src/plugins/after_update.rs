use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::os_fs::{holder_still_running, holder_text, parse_holder};
use super::programs::{self, LEASES, Places};
use crate::fs_modes::{NO_FOLLOW, OpenFlags, UnixMode};

mod os;
pub mod verified_exec;

use os::Group;

pub const MARKER: &str = ".after-update";
pub const CLAIM: &str = ".after-update-claim";
pub const STEP_DEADLINE: Duration = Duration::from_secs(300);
pub const STEP_GRACE: Duration = Duration::from_secs(3);
pub const QUIT_GRACE: Duration = Duration::from_secs(1);
pub const QUIT_REAP: Duration = Duration::from_millis(500);
pub const QUIT_BUDGET: Duration = Duration::from_millis(2500);
pub const QUIT_STOPS_FILE: &str = "after-update-quit-stops.json";
pub const PROGRAMS_HOME: &str = "ProgramsHome";
const POLL: Duration = Duration::from_millis(10);
const STUCK: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuitStops {
    pub exited_on_term: u64,
    pub killed: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    Code(i32),
    Failed,
    Interrupted,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotStarted {
    Failed,
    Quitting,
}

#[derive(Default)]
struct Book {
    groups: HashMap<u32, Arc<Group>>,
    stopped: HashSet<u32>,
    settling: HashSet<u32>,
    launching: usize,
    quitting: bool,
}

#[derive(Default)]
pub struct Runs {
    book: Mutex<Book>,
}

static RUNS: LazyLock<Runs> = LazyLock::new(Runs::default);

pub fn runs() -> &'static Runs {
    &RUNS
}

fn until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

impl Runs {
    pub fn is_quitting(&self) -> bool {
        self.book.lock().quitting
    }

    pub fn running(&self) -> usize {
        let book = self.book.lock();
        book.groups.len() + book.launching
    }

    fn group(&self, id: u32) -> Option<Arc<Group>> {
        self.book.lock().groups.get(&id).cloned()
    }

    pub fn spawn(
        &self,
        program: &Path,
        arguments: &[String],
        environment: &[(String, String)],
        directory: &Path,
    ) -> Result<Child, NotStarted> {
        {
            let mut book = self.book.lock();
            if book.quitting {
                return Err(NotStarted::Quitting);
            }
            book.launching += 1;
        }
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env_clear()
            .envs(environment.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        os::prepare(&mut command);
        let spawned = crate::spawn::spawn(&mut command).and_then(Group::adopt);
        let mut book = self.book.lock();
        let Ok((mut child, group)) = spawned else {
            book.launching -= 1;
            return Err(NotStarted::Failed);
        };
        let refused = if book.quitting {
            Some(NotStarted::Quitting)
        } else {
            group.start().err().map(|_| NotStarted::Failed)
        };
        if let Some(refused) = refused {
            drop(book);
            group.stop(true);
            let _ = child.wait();
            self.book.lock().launching -= 1;
            return Err(refused);
        }
        book.launching -= 1;
        book.groups.insert(child.id(), Arc::new(group));
        Ok(child)
    }

    fn stop_unless_stopped(&self, id: u32, hard: bool) -> bool {
        let book = self.book.lock();
        let Some(group) = book.groups.get(&id).filter(|_| !book.stopped.contains(&id)) else {
            return false;
        };
        group.stop(hard);
        true
    }

    fn end_group(&self, group: &Group, grace: Duration) -> bool {
        if self.stop_unless_stopped(group.id(), false)
            && !until(grace, || group.members_left() == 0)
        {
            self.stop_unless_stopped(group.id(), true);
            until(grace, || group.members_left() == 0);
        }
        group.members_left() == 0
    }

    fn reap(&self, mut child: Child, group: &Group) -> Option<(std::process::ExitStatus, bool)> {
        let id = group.id();
        if !until(STUCK, || group.leader_exited()) {
            return None;
        }
        let end = Instant::now() + QUIT_BUDGET + QUIT_REAP;
        let stopped = loop {
            let mut book = self.book.lock();
            if !book.settling.contains(&id) || Instant::now() >= end {
                book.groups.remove(&id);
                book.settling.remove(&id);
                break book.stopped.remove(&id);
            }
            drop(book);
            std::thread::sleep(POLL);
        };
        child.wait().ok().map(|status| (status, stopped))
    }

    pub fn wait(&self, mut child: Child, deadline: Duration, grace: Duration) -> Ended {
        let id = child.id();
        let Some(group) = self.group(id) else {
            let _ = child.kill();
            let _ = child.wait();
            return Ended::Failed;
        };
        let stopped = || self.book.lock().stopped.contains(&id);
        let exited =
            until(deadline, || group.leader_exited() || stopped()) && group.leader_exited();
        if stopped() {
            if !until(QUIT_GRACE + QUIT_REAP, || group.leader_exited()) {
                let book = self.book.lock();
                if book.groups.contains_key(&id) {
                    group.stop(true);
                }
            }
            self.reap(child, &group);
            return Ended::Interrupted;
        }
        let drained = self.end_group(&group, grace);
        ended(self.reap(child, &group), exited, drained)
    }

    pub fn begin_quit(&self) {
        self.book.lock().quitting = true;
    }

    pub fn stop_for_quit(&self, grace: Duration, budget: Duration) -> QuitStops {
        let began = Instant::now();
        self.book.lock().quitting = true;
        until(QUIT_REAP.min(budget / 4), || {
            self.book.lock().launching == 0
        });
        let term_start = Instant::now();
        let targets: Vec<Arc<Group>> = {
            let mut book = self.book.lock();
            let fresh: Vec<Arc<Group>> = book
                .groups
                .iter()
                .filter(|(id, _)| !book.stopped.contains(*id))
                .map(|(_, group)| Arc::clone(group))
                .collect();
            for group in &fresh {
                book.stopped.insert(group.id());
                book.settling.insert(group.id());
                group.stop(false);
            }
            fresh
        };
        let mut stops = QuitStops::default();
        if targets.is_empty() {
            until(budget.saturating_sub(began.elapsed()), || {
                self.book.lock().launching == 0
            });
            return stops;
        }
        let mut pending: Vec<Arc<Group>> = targets.clone();
        let term_end = term_start + grace.min(budget.saturating_sub(began.elapsed()));
        loop {
            pending.retain(|group| {
                let gone = group.members_left() == 0;
                if gone && os::STOP_IS_GRACEFUL {
                    stops.exited_on_term += 1;
                } else if gone {
                    stops.killed += 1;
                }
                !gone
            });
            if pending.is_empty() || Instant::now() >= term_end {
                break;
            }
            std::thread::sleep(POLL);
        }
        stops.killed += pending.len() as u64;
        {
            let book = self.book.lock();
            for group in pending
                .iter()
                .filter(|group| book.groups.contains_key(&group.id()))
            {
                group.stop(true);
            }
        }
        let kill_end = began + budget.saturating_sub(QUIT_REAP);
        until(kill_end.saturating_duration_since(Instant::now()), || {
            pending.iter().all(|group| group.members_left() == 0)
        });
        {
            let mut book = self.book.lock();
            for group in &targets {
                book.settling.remove(&group.id());
            }
        }
        let left = budget.saturating_sub(began.elapsed());
        until(left, || {
            let book = self.book.lock();
            book.launching == 0
                && targets
                    .iter()
                    .all(|group| !book.groups.contains_key(&group.id()))
        });
        stops
    }
}

fn ended(reaped: Option<(std::process::ExitStatus, bool)>, exited: bool, drained: bool) -> Ended {
    match reaped {
        Some((_, true)) => Ended::Interrupted,
        Some((status, false)) if exited && drained => {
            status.code().map_or(Ended::Failed, Ended::Code)
        }
        _ => Ended::Failed,
    }
}

fn version_folder(places: &Places, plugin: &str, version: &str) -> PathBuf {
    places.plugin_store(plugin).join(version)
}

pub fn needs_run(places: &Places, plugin: &str, version: &str) -> bool {
    let folder = version_folder(places, plugin, version);
    super::os_fs::is_real_folder(&folder) && std::fs::symlink_metadata(folder.join(MARKER)).is_err()
}

fn create_new(path: &Path, text: &[u8]) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .unix_mode(0o600)
        .open_flags(NO_FOLLOW)
        .open(path)
        .and_then(|mut file| file.write_all(text))
        .is_ok()
}

fn claim_is_live(claim: &Path) -> bool {
    let crate::opened_file::Opened::File(file, meta) =
        crate::opened_file::open(claim, crate::opened_file::Links::Refuse)
    else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Some(text) =
        crate::opened_file::read_limited(file, 128).and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return false;
    };
    parse_holder(&text).is_some_and(|(pid, token)| holder_still_running(pid, token))
}

fn unique_beside(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ))
}

fn create_whole(path: &Path, text: &[u8]) -> bool {
    let temp = unique_beside(path);
    if !create_new(&temp, text) {
        return false;
    }
    let linked = std::fs::hard_link(&temp, path).is_ok();
    let _ = std::fs::remove_file(&temp);
    linked
}

pub fn claim(places: &Places, plugin: &str, version: &str) -> bool {
    let claim = version_folder(places, plugin, version).join(CLAIM);
    let text = holder_text(std::process::id());
    programs::with_plugin_lock(places, plugin, || {
        if create_whole(&claim, text.as_bytes()) {
            return true;
        }
        if std::fs::symlink_metadata(&claim).is_err() || claim_is_live(&claim) {
            return false;
        }
        let _ = std::fs::remove_file(&claim);
        create_whole(&claim, text.as_bytes())
    })
    .unwrap_or(false)
}

pub fn release(places: &Places, plugin: &str, version: &str) {
    let _ = std::fs::remove_file(version_folder(places, plugin, version).join(CLAIM));
}

#[derive(Debug, PartialEq, Eq)]
pub enum Leased {
    Held(PathBuf),
    Unavailable,
    Failed,
}

pub fn lease(places: &Places, plugin: &str, version: &str) -> Leased {
    lease_touching(places, plugin, version, |file| {
        file.set_modified(SystemTime::now())
    })
}

fn lease_touching(
    places: &Places,
    plugin: &str,
    version: &str,
    touch: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> Leased {
    let path = version_folder(places, plugin, version)
        .join(LEASES)
        .join(std::process::id().to_string());
    let fresh = unique_beside(&path);
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .unix_mode(0o600)
        .open_flags(NO_FOLLOW)
        .open(&fresh)
    else {
        return Leased::Unavailable;
    };
    let stamped = file
        .write_all(holder_text(std::process::id()).as_bytes())
        .and_then(|()| touch(&file));
    drop(file);
    if stamped.is_err() {
        let _ = std::fs::remove_file(&fresh);
        return Leased::Failed;
    }
    if std::fs::rename(&fresh, &path).is_err() {
        let _ = std::fs::remove_file(&fresh);
        return Leased::Unavailable;
    }
    Leased::Held(path)
}

pub fn mark(places: &Places, plugin: &str, version: &str) {
    create_new(&version_folder(places, plugin, version).join(MARKER), b"");
}

pub fn child_environment(
    places: &Places,
    data_dir: &Path,
    cli_home: Option<&str>,
) -> Vec<(String, String)> {
    let mut environment: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| !k.starts_with("ARDIA_"))
        .collect();
    if places.confined.is_none() {
        return environment;
    }
    let home = places
        .store
        .parent()
        .unwrap_or(data_dir)
        .join(PROGRAMS_HOME);
    let _ = std::fs::create_dir_all(&home);
    let mut set = |key: &str, value: String| {
        environment.retain(|(k, _)| k != key);
        environment.push((key.to_owned(), value));
    };
    set("HOME", home.display().to_string());
    set("ARDIA_DATA_DIR", data_dir.display().to_string());
    if let Some(cli_home) = cli_home {
        set("ARDIA_CLI_HOME", cli_home.to_owned());
    }
    environment
}

pub struct Run {
    pub plugin: String,
    pub version: String,
    pub steps: Vec<(String, Vec<String>)>,
    pub places: Places,
    pub trusted: Box<dyn Fn(&Path) -> bool + Send>,
    pub pinned: Option<Arc<super::official::Pinned>>,
    pub environment: Vec<(String, String)>,
    pub still_asked: Box<dyn Fn() -> bool + Send>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Marked,
    Failed,
    Held,
}

pub fn run_steps(runs: &Runs, run: &Run) -> Outcome {
    if runs.is_quitting() || !claim(&run.places, &run.plugin, &run.version) {
        return Outcome::Held;
    }
    if !needs_run(&run.places, &run.plugin, &run.version) {
        release(&run.places, &run.plugin, &run.version);
        return Outcome::Held;
    }
    let Leased::Held(leased) = lease(&run.places, &run.plugin, &run.version) else {
        release(&run.places, &run.plugin, &run.version);
        return Outcome::Failed;
    };
    let outcome = run_claimed(runs, run);
    let _ = std::fs::remove_file(leased);
    release(&run.places, &run.plugin, &run.version);
    outcome
}

fn run_claimed(runs: &Runs, run: &Run) -> Outcome {
    let directory = std::env::temp_dir();
    let mut succeeded = true;
    for (program, arguments) in &run.steps {
        if !(run.still_asked)() {
            return Outcome::Held;
        }
        let started = programs::while_current(&run.plugin, &run.version, &run.places, |folder| {
            if !(run.trusted)(folder) || !programs::runnable(folder, program) {
                return None;
            }
            let copy = match &run.pinned {
                Some(pinned) => Some(verified_exec::for_step(
                    &run.places,
                    folder,
                    program,
                    pinned,
                )?),
                None => None,
            };
            let path = copy
                .as_ref()
                .map_or_else(|| folder.join(program), |copy| copy.program.clone());
            Some((
                runs.spawn(&path, arguments, &run.environment, &directory),
                copy,
            ))
        });
        match started {
            None => return Outcome::Held,
            Some(None) => return Outcome::Failed,
            Some(Some((Err(NotStarted::Quitting), _))) => return Outcome::Held,
            Some(Some((Err(NotStarted::Failed), _))) => succeeded = false,
            Some(Some((Ok(child), _copy))) => match runs.wait(child, STEP_DEADLINE, STEP_GRACE) {
                Ended::Interrupted => return Outcome::Held,
                Ended::Code(0) => {}
                Ended::Code(_) | Ended::Failed => succeeded = false,
            },
        }
    }
    if succeeded && (run.still_asked)() {
        mark(&run.places, &run.plugin, &run.version);
        Outcome::Marked
    } else {
        Outcome::Failed
    }
}

pub fn record_quit_stops(data_dir: &Path, stops: QuitStops, consent: &str) {
    if consent.is_empty() || (stops.exited_on_term == 0 && stops.killed == 0) {
        return;
    }
    let path = data_dir.join(QUIT_STOPS_FILE);
    let (saved_consent, saved) = read_quit_stops(&path);
    let base = if saved_consent == consent {
        saved
    } else {
        QuitStops::default()
    };
    let doc = json!({
        "consent": consent,
        "exitedOnTerm": base.exited_on_term + stops.exited_on_term,
        "killed": base.killed + stops.killed,
    });
    let temp = unique_beside(&path);
    if create_new(&temp, doc.to_string().as_bytes()) && std::fs::rename(&temp, &path).is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

fn read_quit_stops(path: &Path) -> (String, QuitStops) {
    let Some(doc) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return (String::new(), QuitStops::default());
    };
    let count = |key: &str| doc.get(key).and_then(Value::as_u64).unwrap_or(0);
    (
        doc.get("consent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        QuitStops {
            exited_on_term: count("exitedOnTerm"),
            killed: count("killed"),
        },
    )
}

pub fn take_quit_stops(data_dir: &Path, consent: &str) -> QuitStops {
    let path = data_dir.join(QUIT_STOPS_FILE);
    let (saved_consent, stops) = read_quit_stops(&path);
    let _ = std::fs::remove_file(&path);
    if consent.is_empty() || saved_consent != consent {
        return QuitStops::default();
    }
    ardia_telemetry::counts::add("program_after_update_quit_exits", stops.exited_on_term);
    ardia_telemetry::counts::add("program_after_update_quit_kills", stops.killed);
    stops
}

#[cfg(test)]
mod tests;
