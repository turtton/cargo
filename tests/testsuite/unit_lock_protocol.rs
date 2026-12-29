//! Cross-process protocol tests use event acknowledgements as barriers and
//! controller-supplied elapsed time. No elapsed wall time decides correctness.
#![cfg(all(unix, debug_assertions))]

use crate::prelude::*;
use cargo_test_support::{Project, git, paths, project};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct Event {
    data: Value,
    socket: Option<UnixStream>,
}

impl Event {
    fn text(&self, key: &str) -> &str {
        self.data[key].as_str().unwrap()
    }

    fn lock(&self) -> PathBuf {
        self.text("lock").into()
    }

    fn resume(mut self, elapsed_millis: u64) {
        writeln!(self.socket.take().unwrap(), "{elapsed_millis}").unwrap();
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        if let Some(socket) = &mut self.socket {
            let _ = writeln!(socket, "0");
        }
    }
}

#[derive(Clone, Debug)]
struct Exit {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

enum Notice {
    Event(Event),
    Exit(u32, Exit),
}

struct Controller {
    dir: tempfile::TempDir,
    tx: Sender<Notice>,
    rx: Receiver<Notice>,
    listener: Option<JoinHandle<()>>,
    exits: BTreeMap<u32, Exit>,
    history: Vec<Value>,
    next: usize,
}

impl Controller {
    fn new() -> Self {
        // Project paths can exceed sockaddr_un's limit. TMPDIR is deliberately
        // short in the test environment; tempfile supplies collision isolation.
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("events")).unwrap();
        let (tx, rx) = mpsc::channel();
        let sender = tx.clone();
        let listener = thread::spawn(move || {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                let mut line = String::new();
                BufReader::new(&socket).read_line(&mut line).unwrap();
                if line == "STOP\n" {
                    break;
                }
                let data = serde_json::from_str(&line).unwrap();
                if sender
                    .send(Notice::Event(Event {
                        data,
                        socket: Some(socket),
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            dir,
            tx,
            rx,
            listener: Some(listener),
            exits: BTreeMap::new(),
            history: Vec::new(),
            next: 0,
        }
    }

    fn spawn(&mut self, mut command: Command) -> Build {
        let stdout = self.dir.path().join(format!("{}.stdout", self.next));
        let stderr = self.dir.path().join(format!("{}.stderr", self.next));
        self.next += 1;
        command
            .env(
                "__CARGO_TEST_UNIT_LOCK_SOCKET",
                self.dir.path().join("events"),
            )
            .env("CARGO_FORK_UNIT_CONFLICT_TIMEOUT_SECS", "1")
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let sender = self.tx.clone();
        let (done, cleanup) = mpsc::channel();
        // Cleanup only: protocol assertions await explicit events/child exits.
        // This watchdog prevents an unexpected regression from leaking children
        // if the test runner terminates a blocked test.
        let watchdog = thread::spawn(move || {
            if cleanup.recv_timeout(Duration::from_secs(180)).is_err() {
                kill_group(pid);
            }
        });
        let worker = thread::spawn(move || {
            let status = child.wait().unwrap();
            let _ = done.send(());
            let exit = Exit {
                status,
                stdout: fs::read_to_string(stdout).unwrap(),
                stderr: fs::read_to_string(stderr).unwrap(),
            };
            let _ = sender.send(Notice::Exit(pid, exit));
        });
        Build {
            pid,
            worker: Some(worker),
            watchdog: Some(watchdog),
        }
    }

    fn until(&mut self, pid: u32, phase: &str, package: &str, mode: &str) -> Event {
        loop {
            assert!(
                !self.exits.contains_key(&pid),
                "process {pid} exited before {phase}: {:?}",
                self.exits.get(&pid)
            );
            match self.rx.recv().unwrap() {
                Notice::Event(event) => {
                    self.history.push(event.data.clone());
                    if event.data["pid"] == pid
                        && event.text("phase") == phase
                        && (package.is_empty() || event.text("package") == package)
                        && (mode.is_empty() || event.text("mode") == mode)
                    {
                        return event;
                    }
                    event.resume(0);
                }
                Notice::Exit(pid, exit) => {
                    self.exits.insert(pid, exit);
                }
            }
        }
    }

    fn until_any(&mut self, pid: u32, phases: &[&str], package: &str, mode: &str) -> Event {
        loop {
            assert!(
                !self.exits.contains_key(&pid),
                "process {pid} exited before {phases:?}: {:?}",
                self.exits.get(&pid).map(|e| (&e.stderr, &self.history))
            );
            match self.rx.recv().unwrap() {
                Notice::Event(event) => {
                    self.history.push(event.data.clone());
                    if event.data["pid"] == pid
                        && phases.contains(&event.text("phase"))
                        && (package.is_empty() || event.text("package") == package)
                        && (mode.is_empty() || event.text("mode") == mode)
                    {
                        return event;
                    }
                    event.resume(0);
                }
                Notice::Exit(pid, exit) => {
                    self.exits.insert(pid, exit);
                }
            }
        }
    }

    fn wait(&mut self, pid: u32) -> Exit {
        self.wait_with_reader_elapsed(pid, 0)
    }

    fn wait_with_reader_elapsed(&mut self, pid: u32, reader_elapsed: u64) -> Exit {
        loop {
            if let Some(exit) = self.exits.remove(&pid) {
                return exit;
            }
            match self.rx.recv().unwrap() {
                Notice::Event(event) => {
                    self.history.push(event.data.clone());
                    let elapsed = if event.text("phase") == "ConflictingReaders" {
                        reader_elapsed
                    } else {
                        0
                    };
                    event.resume(elapsed);
                }
                Notice::Exit(pid, exit) => {
                    self.exits.insert(pid, exit);
                }
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Ok(mut socket) = UnixStream::connect(self.dir.path().join("events")) {
            let _ = writeln!(socket, "STOP");
        }
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

struct Build {
    pid: u32,
    worker: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Build {
    fn wait(mut self, controller: &mut Controller) -> Exit {
        let exit = controller.wait(self.pid);
        self.worker.take().unwrap().join().unwrap();
        self.watchdog.take().unwrap().join().unwrap();
        exit
    }

    fn wait_with_reader_elapsed(mut self, controller: &mut Controller, elapsed: u64) -> Exit {
        let exit = controller.wait_with_reader_elapsed(self.pid, elapsed);
        self.worker.take().unwrap().join().unwrap();
        self.watchdog.take().unwrap().join().unwrap();
        exit
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        if self.worker.is_some() {
            kill_group(self.pid);
            let _ = self.worker.take().unwrap().join();
            let _ = self.watchdog.take().unwrap().join();
        }
    }
}

fn kill_group(pid: u32) {
    // Each test child leads its own process group, including rustc/build.rs.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn success(exit: Exit) {
    assert!(exit.status.success(), "{exit:?}");
}

#[cargo_test]
fn different_source_paths_do_not_conflict_with_retained_readers() {
    let (p, alias) = crate::fork_defaults::source_path_fixture();
    let mut command = p.cargo("build -v");
    command.env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT").run();
    // A different consumer avoids the per-project artifact-directory lock.
    let other = project()
        .at("other")
        .file("Cargo.toml", &p.read_file("Cargo.toml"))
        .file("src/main.rs", &p.read_file("src/main.rs"))
        .build();
    let mut controller = Controller::new();
    let holder = controller.spawn(
        p.cargo("build --offline")
            .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
            .build_command(),
    );
    // PlanningFresh is emitted only after acquiring SH; it remains retained
    // until this Cargo exits, exactly like a long-running downstream compile.
    let held = controller.until(holder.pid, "PlanningFresh", "registry_probe", "compile");
    let lock = held.lock();
    observer(&lock, true);
    let second = controller.spawn(
        other
            .cargo("build --offline")
            .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
            .env("CARGO_HOME", alias)
            .build_command(),
    );
    // Production's timeout is 1 second (Controller::spawn). If the old hash
    // collides, the hook advances contention past it without a wall-clock wait.
    let second_pid = second.pid;
    success(second.wait_with_reader_elapsed(&mut controller, 2_000));
    observer(&lock, true);
    assert!(
        !controller
            .history
            .iter()
            .any(|event| { event["pid"] == second_pid && event["phase"] == "ConflictingReaders" })
    );
    held.resume(0);
    success(holder.wait(&mut controller));
    observer(&lock, false);
}

#[cargo_test]
fn shared_docs_do_not_conflict_with_retained_readers() {
    let (p, vendor, alias) = crate::fork_defaults::vendored_source_fixture();
    let command = "doc -p bar --no-deps --offline";
    crate::fork_defaults::vendored_source_cargo(&p, command, &vendor).run();
    let other = project()
        .at("other")
        .file("Cargo.toml", &p.read_file("Cargo.toml"))
        .file("src/main.rs", "fn main() {}")
        .build();
    let mut controller = Controller::new();
    let holder = controller
        .spawn(crate::fork_defaults::vendored_source_cargo(&p, command, &vendor).build_command());
    let held = controller.until(holder.pid, "PlanningFresh", "bar", "compile");
    let lock = held.lock();
    observer(&lock, true);
    for source in [&vendor, &alias] {
        let second = controller.spawn(
            crate::fork_defaults::vendored_source_cargo(&other, command, source).build_command(),
        );
        let pid = second.pid;
        success(second.wait_with_reader_elapsed(&mut controller, 2_000));
        observer(&lock, true);
        assert!(
            !controller
                .history
                .iter()
                .any(|event| event["pid"] == pid && event["phase"] == "ConflictingReaders")
        );
    }
    held.resume(0);
    success(holder.wait(&mut controller));
    observer(&lock, false);
}

#[expect(
    clippy::disallowed_methods,
    reason = "this observer intentionally exercises OS locks independently of Cargo guards"
)]
fn observer(path: &Path, blocked: bool) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let result = file.try_lock();
    if blocked {
        assert!(
            matches!(result, Err(TryLockError::WouldBlock)),
            "{path:?}: {result:?}"
        );
    } else {
        result.unwrap();
    }
}

fn lock_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if entry.file_type().is_file()
            && matches!(
                entry.file_name().to_str(),
                Some(".lock" | ".cargo-unit-write-lock" | ".cargo-gc-lock" | ".cargo-gc-pin.lock")
            )
        {
            paths.push(entry.into_path());
        }
    }
    paths
}

fn native_command(p: &Project, target: &str) -> Command {
    p.cargo("build -j2")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(target)
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .env("INV_MODE", "A")
        .build_command()
}

fn probe_command(p: &Project, args: &str, target: &str, inv_mode: &str) -> Command {
    p.cargo(args)
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(target)
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .env("INV_MODE", inv_mode)
        .build_command()
}

fn writer_fixture(custom: bool, shared: &Path) -> Project {
    let build = if custom {
        "build = 'build.rs'"
    } else {
        "build = false"
    };
    project()
        .file(
            "Cargo.toml",
            "[package]\nname='consumer'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nprobe={path='probe'}\n[workspace]\n",
        )
        .file("src/main.rs", "fn main() { println!(\"{}\", probe::value()); }")
        .file(
            "probe/Cargo.toml",
            &format!("[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n{build}\n"),
        )
        .file(
            "probe/src/lib.rs",
            if custom {
                "pub fn value() -> &'static str { env!(\"GENERATED\") }"
            } else {
                "pub fn value() -> &'static str { option_env!(\"INV_MODE\").unwrap() }"
            },
        )
        .file(
            ".cargo/config.toml",
            &format!("[build]\nbuild-dir={:?}\n", shared.to_str().unwrap()),
        )
        .file(
            "probe/build.rs",
            r#"
            fn main() {
                use std::io::Write;
                let path = std::env::var_os("SCRIPT_COUNTER").unwrap();
                let mut count = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
                writeln!(count, "run").unwrap();
                println!("cargo:rerun-if-changed=build.rs");
                println!("cargo:rustc-env=GENERATED=A");
            }
            "#,
        )
        .build()
}

fn writer_outlives_conflict_budget(custom: bool) {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(custom, &shared);
    let wrapper = controller.dir.path().join("rustc-wrapper");
    let compile_count = controller.dir.path().join("compile-count");
    let script_count = controller.dir.path().join("script-count");
    fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$COMPILE_COUNTER\"\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let command = |target: &str| {
        let mut command = native_command(&p, target);
        command
            .env("RUSTC_WRAPPER", &wrapper)
            .env("COMPILE_COUNTER", &compile_count)
            .env("SCRIPT_COUNTER", &script_count);
        command
    };
    let mode = if custom {
        "run-build-script"
    } else {
        "compile"
    };
    let first = controller.spawn(command("target-one"));
    let ready = controller.until(first.pid, "ReadyToRun", "probe", mode);
    let second = controller.spawn(command("target-two"));
    let waiter = controller.until(second.pid, "ReadyToRun", "probe", mode);
    assert_eq!(ready.lock(), waiter.lock());
    ready.resume(0);
    let writing = controller.until(first.pid, "WriterAcquired", "probe", mode);
    let unit = writing.lock();
    waiter.resume(0);
    controller
        .until(second.pid, "WaitingWriter", "probe", mode)
        .resume(10_000);
    let still_waiting = controller.until(second.pid, "WaitingWriter", "probe", mode);
    observer(&unit, true);
    writing.resume(0);
    // Expand the non-atomic downgrade gap. The gate must remain exclusive
    // even though the unit itself is momentarily unlocked.
    let gap = controller.until(first.pid, "DowngradeGap", "probe", mode);
    observer(&unit, false);
    let gate = unit.parent().unwrap().join(".cargo-unit-write-lock");
    observer(&gate, true);
    gap.resume(0);
    let validated = controller.until(first.pid, "SharedValidated", "probe", mode);
    observer(&gate, true);
    observer(&unit, true);
    validated.resume(0);
    let released = controller.until(first.pid, "GateReleased", "probe", mode);
    observer(&gate, false);
    observer(&unit, true);
    released.resume(0);
    success(first.wait(&mut controller));
    still_waiting.resume(10_000);
    controller
        .until(second.pid, "FreshReuse", "probe", mode)
        .resume(0);
    success(second.wait(&mut controller));
    let compiles = fs::read_to_string(&compile_count).unwrap();
    assert_eq!(
        compiles
            .lines()
            .filter(|l| l.contains("--crate-name probe "))
            .count(),
        1,
        "{compiles}"
    );
    if custom {
        assert_eq!(fs::read_to_string(script_count).unwrap(), "run\n");
    }
    for target in ["target-one", "target-two"] {
        let output = Command::new(p.root().join(target).join("debug/consumer"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"A\n");
    }
    for path in lock_paths(&shared) {
        observer(&path, false);
    }
}

#[cargo_test]
fn legacy_script_ignores_actual_output_roots_but_not_similarly_named_sources() {
    use cargo_test_support::paths::CargoPathExt as _;
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("GENERATED")); }"#,
        )
        // Only the actual output roots are excluded, not every build-dir name.
        .file("src/build-dir/input", "A")
        .file(
            "build.rs",
            r#"
            fn main() {
                let value = std::fs::read_to_string("src/build-dir/input").unwrap();
                println!("cargo:rustc-env=GENERATED={value}");
            }
        "#,
        )
        .file(
            ".cargo/config.toml",
            "[build]\nbuild-dir='.generated/build'\n",
        )
        .build();
    let mut controller = Controller::new();
    let first = controller.spawn(native_command(&p, ".generated/artifacts"));
    controller
        .until(first.pid, "SharedValidated", "foo", "run-build-script")
        .resume(0);
    success(first.wait(&mut controller));
    run_binary(&p.root().join(".generated/artifacts/debug/foo"), b"A\n");

    let second = controller.spawn(native_command(&p, ".generated/artifacts"));
    let second_pid = second.pid;
    controller
        .until(second.pid, "PlanningFresh", "foo", "run-build-script")
        .resume(0);
    success(second.wait(&mut controller));
    assert!(
        !controller
            .history
            .iter()
            .any(|e| e["pid"] == second_pid && e["phase"] == "WriterAcquired")
    );

    // Establish the source/artifact timestamp relationship without waiting for
    // filesystem clock resolution or asserting any wall-clock duration.
    p.root().move_into_the_past();
    p.change_file("src/build-dir/input", "B");
    let third = controller.spawn(native_command(&p, ".generated/artifacts"));
    controller
        .until(third.pid, "WriterAcquired", "foo", "run-build-script")
        .resume(0);
    success(third.wait(&mut controller));
    run_binary(&p.root().join(".generated/artifacts/debug/foo"), b"B\n");
}

#[cargo_test]
fn ordinary_writer_outlives_reader_deadline() {
    writer_outlives_conflict_budget(false);
}

#[cargo_test]
fn build_script_writer_outlives_reader_deadline_and_replays_output() {
    writer_outlives_conflict_budget(true);
}

fn queued_probe_rechecks(scenario: &str) {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(false, &shared);
    if scenario == "external" {
        p.change_file("external", "A");
        p.change_file(
            "probe/src/lib.rs",
            "pub fn value() -> &'static str { include_str!(\"../../external\") }",
        );
    }
    let first_command = if scenario == "force" {
        p.cargo("check -p probe --lib")
            .arg("-Zfine-grain-locking")
            .arg("--target-dir=target-one")
            .masquerade_as_nightly_cargo(&["fine grain locking"])
            .env("INV_MODE", "A")
            .build_command()
    } else {
        native_command(&p, "target-one")
    };
    let first = controller.spawn(first_command);
    let ready = controller.until(first.pid, "ReadyToRun", "probe", "compile");
    let mut command = if scenario == "force" {
        p.cargo("fix -p probe --lib --allow-no-vcs")
            .arg("-Zfine-grain-locking")
            .arg("--target-dir=target-two")
            .masquerade_as_nightly_cargo(&["fine grain locking"])
            .env("INV_MODE", "A")
            .build_command()
    } else {
        native_command(&p, "target-two")
    };
    if scenario == "env" {
        command.env("INV_MODE", "B");
    }
    let second = controller.spawn(command);
    let waiting = controller.until(second.pid, "ReadyToRun", "probe", "compile");
    let unit = ready.lock().parent().unwrap().to_path_buf();
    assert_eq!(ready.lock(), waiting.lock());
    ready.resume(0);
    success(first.wait(&mut controller));
    match scenario {
        "external" => {
            // Explicitly make the reference old; no filesystem-clock wait.
            filetime::set_file_mtime(
                unit.join("fingerprint/dep-lib-probe"),
                filetime::FileTime::from_unix_time(1, 0),
            )
            .unwrap();
            p.change_file("external", "B");
        }
        "missing-output" => {
            let output = walkdir::WalkDir::new(unit.join("out"))
                .into_iter()
                .map(Result::unwrap)
                .find(|entry| entry.path().extension().is_some_and(|ext| ext == "rlib"))
                .unwrap();
            fs::remove_file(output.path()).unwrap();
        }
        "env" | "force" => {}
        _ => panic!("unknown scenario"),
    }
    let second_pid = second.pid;
    waiting.resume(0);
    controller
        .until(second_pid, "WriterAcquired", "probe", "compile")
        .resume(0);
    success(second.wait(&mut controller));
    assert!(
        !controller
            .history
            .iter()
            .any(|event| event["pid"] == second_pid
                && event["package"] == "probe"
                && event["phase"] == "FreshReuse")
    );
    if scenario != "force" {
        run_binary(
            &p.root().join("target-two/debug/consumer"),
            if matches!(scenario, "env" | "external") {
                b"B\n"
            } else {
                b"A\n"
            },
        );
    }
}

#[cargo_test]
fn queued_probe_reloads_latest_dep_info_environment() {
    queued_probe_rechecks("env");
}

#[cargo_test]
fn queued_probe_rechecks_external_file_mtime() {
    queued_probe_rechecks("external");
}

#[cargo_test]
fn queued_probe_rechecks_missing_outputs() {
    queued_probe_rechecks("missing-output");
}

#[cargo_test]
fn queued_probe_honors_force_rebuild_after_another_writer_finishes() {
    queued_probe_rechecks("force");
}

fn queued_probe_rechecks_checkout_marker(state: &str) {
    let mut controller = Controller::new();
    let home = controller.dir.path().join("cargo-home");
    let (p, wt, _) = abba_fixture();
    let first = controller.spawn(fork_command(&p, &p.root(), &home, "build -p a -j1", "A"));
    let ready = controller.until(first.pid, "ReadyToRun", "a", "compile");
    let second = controller.spawn(fork_command(&p, &wt, &home, "build -p a -j1", "A"));
    let waiting = controller.until(second.pid, "ReadyToRun", "a", "compile");
    assert_eq!(ready.lock(), waiting.lock());
    let marker = ready.lock().parent().unwrap().join(".cargo-checkout");
    ready.resume(0);
    success(first.wait(&mut controller));
    // A complete hash/output is insufficient if checkout policy denies reuse.
    fs::write(marker, format!("another-checkout\n{state}\n")).unwrap();
    waiting.resume(0);
    controller
        .until(second.pid, "WriterAcquired", "a", "compile")
        .resume(0);
    success(second.wait(&mut controller));
}

#[cargo_test]
fn queued_probe_rechecks_bound_checkout_marker() {
    queued_probe_rechecks_checkout_marker("bound");
}

#[cargo_test]
fn queued_probe_rechecks_unverified_checkout_marker() {
    queued_probe_rechecks_checkout_marker("unverified");
}

/// The A build must stop instead of linking the `probe` that another build made
/// from B's inputs, and running it again must recover.
fn assert_stopped_then_recovers(p: &Project, exit: Exit) {
    assert!(!exit.status.success(), "{exit:?}");
    for text in [
        "changed after this build checked it",
        "package `probe`",
        "retry the build",
    ] {
        assert!(exit.stderr.contains(text), "{text}: {exit:?}");
    }
    let output = probe_command(p, "build -j2", "target-one", "A")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    run_binary(&p.root().join("target-one/debug/consumer"), b"A\n");
}

#[cargo_test]
fn planned_dependency_recheck_after_waiting_for_writer() {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(false, &shared);
    // Build `probe` alone, so that `consumer` is still dirty below.
    let output = probe_command(&p, "build -j2 -p probe", "target-one", "A")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let writer = controller.spawn(probe_command(&p, "build -j2 -p probe", "target-two", "B"));
    let writing = controller.until(writer.pid, "WriterAcquired", "probe", "compile");
    // Planning `consumer` reads `probe` while it is still A's, then waits.
    let planner = controller.spawn(probe_command(&p, "build -j2", "target-one", "A"));
    let waiting = controller.until(planner.pid, "WaitingWriter", "probe", "compile");
    assert_eq!(writing.lock(), waiting.lock());
    writing.resume(0);
    success(writer.wait(&mut controller));
    waiting.resume(0);
    let exit = planner.wait(&mut controller);
    assert!(!exit.status.success(), "{exit:?}");
    // Nothing was built from the outdated check.
    assert!(!p.root().join("target-one/debug/consumer").exists());
    assert_stopped_then_recovers(&p, exit);
}

#[cargo_test]
fn planned_dependency_recheck_without_waiting() {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(false, &shared);
    let output = probe_command(&p, "build -j2", "target-one", "A")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let planner = controller.spawn(probe_command(&p, "build -j2", "target-one", "A"));
    // `consumer` is locked and `probe` memoized, but not yet locked.
    let planned = controller.until(planner.pid, "PlanningFresh", "consumer", "compile");
    let writer = controller.spawn(probe_command(&p, "build -j2 -p probe", "target-two", "B"));
    success(writer.wait(&mut controller));
    planned.resume(0);
    let pid = planner.pid;
    let exit = planner.wait(&mut controller);
    assert!(!controller.history.iter().any(|event| event["pid"] == pid
        && event["package"] == "probe"
        && event["phase"] == "WaitingWriter"));
    assert_stopped_then_recovers(&p, exit);
}

fn fork_command(p: &Project, cwd: &Path, home: &Path, args: &str, mode: &str) -> Command {
    p.cargo(args)
        .cwd(cwd)
        .env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT")
        .env("CARGO_HOME", home)
        .env("CARGO_SHARED_DEPS", "0")
        .env("INV_MODE", mode)
        .build_command()
}

fn out_link_collector(p: &Project, cwd: &Path, home: &Path) -> Command {
    let mut command = fork_command(p, cwd, home, "build -p gc-driver", "GC");
    command.env("CARGO_BUILD_GC_FREQUENCY", "always");
    command
}

// Age fixture data, not an elapsed-time deadline: every candidate is older than
// the default idle-project retention period before either process starts.
fn idle_project_fixture(controller: &mut Controller) -> (Project, Project, PathBuf, PathBuf) {
    aged_project_fixture(controller, filetime::FileTime::from_unix_time(1, 0))
}

fn aged_project_fixture(
    controller: &mut Controller,
    old: filetime::FileTime,
) -> (Project, Project, PathBuf, PathBuf) {
    let victim = project()
        .at("victim")
        .file(
            "Cargo.toml",
            "[package]\nname='victim'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .build();
    let collector = project()
        .at("collector")
        .file(
            "Cargo.toml",
            "[package]\nname='collector'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("src/lib.rs", "pub fn value() -> u32 { 2 }")
        .build();
    let home = controller.dir.path().join("project-gc-home");
    let mut seed = fork_command(&victim, &victim.root(), &home, "build --lib", "seed");
    seed.env("CARGO_BUILD_GC_FREQUENCY", "never");
    success(controller.spawn(seed).wait(controller));
    let roots: Vec<_> = fs::read_dir(home.join("targets"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(roots.len(), 1, "{roots:?}");
    let root = roots.into_iter().next().unwrap();
    age_tree(&root, old);
    (victim, collector, home, root)
}

#[cargo_test]
fn idle_project_gc_preserves_a_new_profile_started_after_candidate_observation() {
    use std::os::unix::fs::MetadataExt as _;
    let mut controller = Controller::new();
    let (victim, collector, home, root) = idle_project_fixture(&mut controller);
    let mut collect = fork_command(&collector, &collector.root(), &home, "build --lib", "GC");
    collect
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_SHARED_DEPS", "1");
    let collect = controller.spawn(collect);
    let candidate = controller.until(collect.pid, "ProjectGcCandidate", "", "gc");
    assert_eq!(candidate.lock(), root);
    // The collector has observed only debug/.cargo-build-lock. A new release
    // profile must be protected without depending on that directory snapshot.
    let mut build = fork_command(&victim, &victim.root(), &home, "build --lib --release", "B");
    build.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let build = controller.spawn(build);
    let linked = controller.until(build.pid, "OutDirLinked", "victim", "compile");
    let link = linked.lock();
    let lock = link.with_extension("lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    candidate.resume(0);
    success(collect.wait(&mut controller));
    let preserved = link.is_symlink() && lock.is_file();
    linked.resume(0);
    // Run actual rustc before checking preservation, retaining its real failure
    // when a collector removes the active profile's output paths.
    success(build.wait(&mut controller));
    assert!(preserved, "GC removed an active new profile: {link:?}");
    assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
}

#[cargo_test]
fn idle_project_gc_waiter_reopens_a_lock_from_a_removed_project() {
    use std::os::unix::fs::MetadataExt as _;
    let mut controller = Controller::new();
    let (victim, collector, home, root) = idle_project_fixture(&mut controller);
    let mut collect = fork_command(&collector, &collector.root(), &home, "build --lib", "GC");
    collect
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_SHARED_DEPS", "1");
    let collect = controller.spawn(collect);
    let removing = controller.until(collect.pid, "ProjectGcAcquired", "", "gc");
    assert_eq!(removing.lock(), root);
    let mut build = fork_command(&victim, &victim.root(), &home, "build --lib --release", "B");
    build.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let build = controller.spawn(build);
    let opened = controller.until(build.pid, "ProjectGcOpened", "", "layout");
    let lock = opened.lock();
    assert_eq!(lock.parent().unwrap(), root);
    assert!(
        !root.join("release").exists(),
        "profile creation must follow project SH"
    );
    // Retain the descriptor so its inode cannot be recycled for the new root.
    // The builder also opened this inode but has not yet tried its shared lock.
    let old_file = File::open(&lock).unwrap();
    let old_inode = old_file.metadata().unwrap().ino();
    opened.resume(0);
    removing.resume(0);
    // No timing guess about whether the builder already blocked on SH: either
    // way, it must reject the old descriptor and open the current path again.
    let reopened = controller.until(build.pid, "ProjectGcOpened", "", "layout");
    assert_eq!(reopened.lock(), lock);
    assert_ne!(fs::metadata(&lock).unwrap().ino(), old_inode);
    assert!(root.join("CACHEDIR.TAG").is_file());
    assert!(!root.join("release").exists());
    success(collect.wait(&mut controller));
    reopened.resume(0);
    success(build.wait(&mut controller));
    assert!(root.join("release/.out").is_dir());
}

// Age fixture data, not an elapsed-time deadline.
fn days_ago(days: i64) -> filetime::FileTime {
    filetime::FileTime::from_unix_time(filetime::FileTime::now().unix_seconds() - days * 86_400, 0)
}

fn age_tree(root: &Path, time: filetime::FileTime) {
    for entry in walkdir::WalkDir::new(root).contents_first(true) {
        filetime::set_symlink_file_times(entry.unwrap().path(), time, time).unwrap();
    }
}

fn gc_command(p: &Project, home: &Path) -> Command {
    let mut command = fork_command(p, &p.root(), home, "build --lib", "GC");
    command
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_SHARED_DEPS", "1");
    command
}

#[cargo_test]
fn idle_project_strip_preserves_incremental_of_a_build_started_after_candidate_observation() {
    let mut controller = Controller::new();
    let (victim, collector, home, root) = aged_project_fixture(&mut controller, days_ago(2));
    // Idle for more than a day, less than the week after which it goes whole.
    let incremental = root.join("debug/incremental/victim-1/session");
    let stale_tmp = root.join("tmp/old-test/file");
    for file in [&incremental, &stale_tmp] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "x").unwrap();
    }
    age_tree(&root, days_ago(2));
    let collect = controller.spawn(gc_command(&collector, &home));
    let candidate = controller.until(collect.pid, "ProjectGcStripCandidate", "", "gc");
    assert_eq!(candidate.lock(), root);
    // The project's last use is only rewritten when a build ends, so a build
    // that starts now still looks idle to the collector.
    let mut build = fork_command(&victim, &victim.root(), &home, "build --lib", "B");
    build.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let build = controller.spawn(build);
    let held = controller.until(build.pid, "ProjectGcAcquired", "", "layout");
    assert_eq!(held.lock().parent().unwrap(), root);
    candidate.resume(0);
    success(collect.wait(&mut controller));
    let preserved = incremental.is_file() && stale_tmp.is_file();
    held.resume(0);
    success(build.wait(&mut controller));
    assert!(preserved, "GC stripped a project a build holds");

    // With no build holding the project, the same entries go.
    age_tree(&root, days_ago(2));
    success(
        controller
            .spawn(gc_command(&collector, &home))
            .wait(&mut controller),
    );
    assert!(!incremental.exists() && !stale_tmp.exists());
}

#[cargo_test]
fn foreign_outputs_gc_skips_a_profile_a_stock_cargo_locked_after_candidate_observation() {
    let mut controller = Controller::new();
    let p = project()
        .at("foreign")
        .file(
            "Cargo.toml",
            "[package]\nname='foreign'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .build();
    let home = controller.dir.path().join("foreign-gc-home");
    let mut seed = fork_command(&p, &p.root(), &home, "build --lib", "seed");
    seed.env("CARGO_BUILD_GC_FREQUENCY", "never");
    success(controller.spawn(seed).wait(&mut controller));
    // What a stock Cargo builds in `target/debug`, with the lock it holds
    // for the whole build, and nothing written for more than an hour.
    let profile = p.root().join("target/debug");
    assert!(profile.join(".cargo-lock").is_file());
    let output = profile.join("deps/stock.rlib");
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(&output, "x").unwrap();
    let lock_file = profile.join(".cargo-build-lock");
    fs::write(&lock_file, "").unwrap();
    for path in [&output, &output.parent().unwrap().to_path_buf()] {
        filetime::set_file_mtime(path, days_ago(2)).unwrap();
    }
    let collect = controller.spawn(gc_command(&p, &home));
    let candidate = controller.until(collect.pid, "ForeignOutputsCandidate", "", "gc");
    assert_eq!(candidate.lock(), profile);
    // The stock Cargo starts after the collector observed the stale outputs.
    let stock = OpenOptions::new().write(true).open(&lock_file).unwrap();
    stock.lock().unwrap();
    candidate.resume(0);
    success(collect.wait(&mut controller));
    let preserved = output.is_file();
    drop(stock);
    assert!(preserved, "GC removed outputs of a running stock Cargo");

    // Once nothing holds the profile, they go.
    success(
        controller
            .spawn(gc_command(&p, &home))
            .wait(&mut controller),
    );
    assert!(!output.exists());
}

#[cargo_test]
fn out_link_gc_preserves_an_active_compile_with_an_unresolvable_target() {
    use std::os::unix::fs::MetadataExt as _;
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    // GC-disabled builders must participate in the same output-link protocol.
    for frequency in ["never", "always"] {
        let home = controller.dir.path().join(frequency);
        let mut command = fork_command(&p, &p.root(), &home, "build -p a", "A");
        command.env("CARGO_BUILD_GC_FREQUENCY", frequency);
        let builder = controller.spawn(command);
        let linked = controller.until(builder.pid, "OutDirLinked", "a", "compile");
        let link = linked.lock();
        let lock = link.with_extension("lock");
        let inode = fs::metadata(&lock).unwrap().ino();
        observer(&lock, true);
        let out = fs::read_link(&link).unwrap();
        let hidden = out.with_file_name("hidden-out");
        // Model another mount namespace: the collector cannot resolve the
        // builder's absolute target. Keep the package/unit/lock inodes intact.
        fs::rename(&out, &hidden).unwrap();
        assert!(link.is_symlink() && !link.exists());
        let collector = controller.spawn(out_link_collector(&p, &gc, &home));
        success(collector.wait(&mut controller));
        let preserved = link.is_symlink() && fs::metadata(&lock).is_ok_and(|m| m.ino() == inode);
        fs::rename(&hidden, &out).unwrap();
        linked.resume(0);
        // On the old collector rustc fails here through its missing .out path.
        // Do not tie this assertion to a particular rustc temp-dir diagnostic.
        success(builder.wait(&mut controller));
        assert!(preserved, "GC removed an active output link or its lock");
        assert!(link.is_dir());
        assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
        observer(&lock, false);
    }
}

#[cargo_test]
fn out_link_gc_rechecks_a_candidate_after_a_builder_repoints_it() {
    use std::os::unix::fs::symlink;
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    let seed = controller.spawn(fork_command(&p, &p.root(), &home, "build -p a", "A"));
    let linked = controller.until(seed.pid, "OutDirLinked", "a", "compile");
    let link = linked.lock();
    linked.resume(0);
    success(seed.wait(&mut controller));
    fs::remove_file(&link).unwrap();
    symlink(home.join("missing"), &link).unwrap();
    let collector = controller.spawn(out_link_collector(&p, &gc, &home));
    let candidate = controller.until(collector.pid, "OutLinkCandidate", "", "gc");
    assert_eq!(candidate.lock(), link);
    // A real builder replaces the stale link after GC's observation. Let it
    // finish so GC can acquire EX: skipping a busy lock alone cannot pass this.
    p.change_file("a/src/lib.rs", "pub fn mode() -> &'static str { \"new\" }");
    let builder = controller.spawn(fork_command(&p, &p.root(), &home, "build -p a", "A"));
    success(builder.wait(&mut controller));
    let target = fs::read_link(&link).unwrap();
    assert!(link.is_dir());
    candidate.resume(0);
    success(collector.wait(&mut controller));
    assert_eq!(fs::read_link(&link).unwrap(), target);
    assert!(link.is_dir());
}

#[cargo_test]
fn out_link_gc_only_removes_unused_dangling_links_and_retains_lock_inodes() {
    use std::os::unix::fs::{MetadataExt as _, symlink};
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    let seed = controller.spawn(fork_command(&p, &p.root(), &home, "build -p a", "A"));
    let linked = controller.until(seed.pid, "OutDirLinked", "a", "compile");
    let normal = linked.lock();
    linked.resume(0);
    success(seed.wait(&mut controller));
    let links = normal.parent().unwrap();
    let dangling = links.join("unused");
    let orphan = links.join("no-lock-yet");
    let tmp = links.join("unused.tmp123");
    let ordinary = links.join("ordinary");
    let unknown = links.join("unknown-target");
    let lock_error = links.join("unopenable-lock");
    for link in [&dangling, &orphan, &tmp, &lock_error] {
        symlink(home.join("missing"), link).unwrap();
    }
    // ELOOP is not proof of a missing target.
    symlink(&unknown, &unknown).unwrap();
    fs::write(&ordinary, b"not a link").unwrap();
    fs::create_dir(lock_error.with_extension("lock")).unwrap();
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dangling.with_extension("lock"))
        .unwrap();
    let inode = lock.metadata().unwrap().ino();
    let collector = controller.spawn(out_link_collector(&p, &gc, &home));
    let exit = collector.wait(&mut controller);
    assert!(
        exit.stderr.contains("failed to clean the build directory"),
        "{exit:?}"
    );
    success(exit);
    assert!(!dangling.is_symlink());
    assert!(!orphan.is_symlink());
    assert!(orphan.with_extension("lock").is_file());
    assert_eq!(
        fs::metadata(dangling.with_extension("lock")).unwrap().ino(),
        inode
    );
    // Locking the retained descriptor still excludes an opener by pathname.
    lock.lock().unwrap();
    observer(&dangling.with_extension("lock"), true);
    assert!(normal.is_dir());
    assert!(tmp.is_symlink());
    assert!(unknown.is_symlink());
    assert!(lock_error.is_symlink());
    assert_eq!(fs::read(&ordinary).unwrap(), b"not a link");
}

#[cargo_test]
fn package_gc_protection_precedes_creation_of_new_unit_outputs() {
    new_unit_outputs_survive_gc(false);
}

#[cargo_test]
fn package_gc_protection_precedes_creation_of_new_unit_outputs_with_early_release() {
    new_unit_outputs_survive_gc(true);
}

fn new_unit_outputs_survive_gc(early_release: bool) {
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    if early_release {
        enable_early_release(&home);
    }
    let builder = controller.spawn(fork_command(
        &p,
        &p.root(),
        &home,
        "build -p consumer-b -j1",
        "A",
    ));
    // a sorts first. On the old code b and consumer-b already have unmarked
    // out directories but no GC protection, so the collector deletes them.
    let first = controller.until(builder.pid, "PackageGcAcquired", "a", "compile");
    let mut command = out_link_collector(&p, &gc, &home);
    command
        .env("CARGO_BUILD_GC_MAX_UNUSED", "0 seconds")
        .env("CARGO_BUILD_GC_MAX_SIZE", "0");
    let collector = controller.spawn(command);
    success(collector.wait(&mut controller));
    first.resume(0);
    success(builder.wait(&mut controller));
    run_binary(&p.bin("consumer-b"), b"A A\n");
}

// Early-release mode: the marker lets a build give up its package GC locks once
// it has pinned its units.

fn early_release_marker(home: &Path) -> PathBuf {
    home.join("targets/.cargo-gc-early-release")
}

fn enable_early_release(home: &Path) {
    fs::create_dir_all(home.join("targets")).unwrap();
    fs::write(early_release_marker(home), "").unwrap();
}

/// A release build of an unrelated package in another worktree that collects
/// everything it may, run to completion.
fn collect_everything(
    controller: &mut Controller,
    p: &Project,
    gc: &Path,
    home: &Path,
    pkg_dir: &Path,
) {
    // `<build-dir>/debug/build/<pkg>`
    let ran = pkg_dir.ancestors().nth(3).unwrap().join(".cargo-gc-last");
    let _ = fs::remove_file(&ran);
    let mut command = fork_command(p, gc, home, "build --release -p gc-driver", "GC");
    command
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_BUILD_GC_MAX_UNUSED", "0 seconds")
        .env("CARGO_BUILD_GC_MAX_SIZE", "0");
    let exit = controller.spawn(command).wait(controller);
    assert!(
        !exit.stderr.contains("failed to clean the build directory"),
        "{exit:?}"
    );
    success(exit);
    assert!(ran.is_file(), "the collector did not run");
}

fn tree_bytes(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.metadata().unwrap().len())
        .sum()
}

/// Builds `consumer-b`, then changes its dependency `a`, so that the unit of
/// `a` it just built is superseded. Returns that unit's directory.
fn superseded_unit_of_a(controller: &mut Controller, p: &Project, home: &Path) -> PathBuf {
    let mut command = fork_command(p, &p.root(), home, "build -p consumer-b -j1", "A");
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let seed = controller.spawn(command);
    let ready = controller.until(seed.pid, "ReadyToRun", "a", "compile");
    let v1 = ready.lock().parent().unwrap().to_path_buf();
    ready.resume(0);
    success(seed.wait(controller));
    p.change_file("a/src/lib.rs", "pub fn mode() -> &'static str { \"v2\" }");
    v1
}

fn rebuild_of_a(p: &Project, home: &Path) -> Command {
    let mut command = fork_command(p, &p.root(), home, "build -p consumer-b -j1", "A");
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    command
}

#[cargo_test]
fn gc_keeps_superseded_units_of_a_package_being_built() {
    gc_beside_a_build_of_a_new_variant(false, true);
}

#[cargo_test]
fn early_release_lets_gc_collect_superseded_units_of_a_package_being_built() {
    gc_beside_a_build_of_a_new_variant(true, true);
}

#[cargo_test]
fn early_release_pins_units_with_gc_disabled() {
    gc_beside_a_build_of_a_new_variant(true, false);
}

fn gc_beside_a_build_of_a_new_variant(early_release: bool, gc_enabled: bool) {
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    if early_release {
        enable_early_release(&home);
    }
    let v1 = superseded_unit_of_a(&mut controller, &p, &home);
    let pkg = v1.parent().unwrap();
    let mut command = rebuild_of_a(&p, &home);
    if !gc_enabled {
        command.env("CARGO_BUILD_GC_ENABLED", "false");
    }
    let builder = controller.spawn(command);
    let ready = controller.until(builder.pid, "ReadyToRun", "a", "compile");
    let v2 = ready.lock().parent().unwrap().to_path_buf();
    assert_ne!(v1, v2);
    observer(&pkg.join(".cargo-gc-lock"), !early_release);
    let pin = v2.join(".cargo-gc-pin.lock");
    if early_release {
        observer(&pin, true);
    } else {
        assert!(!pin.exists());
    }
    let before = tree_bytes(pkg);
    let superseded = tree_bytes(&v1);
    assert!(superseded > 0);

    collect_everything(&mut controller, &p, &gc, &home, pkg);
    // Observed before the builder resumes: it removes superseded units itself
    // once it is done.
    assert!(v2.is_dir());
    assert_eq!(v1.is_dir(), !early_release);
    if early_release {
        assert_eq!(tree_bytes(pkg), before - superseded);
    }
    ready.resume(0);
    success(builder.wait(&mut controller));
    run_binary(&p.bin("consumer-b"), b"v2 A\n");
}

/// The test stands in for a collector that has locked everything up to `.lock`
/// of the new unit of `a` and not yet reached its pin, while the builder is
/// about to take the writer gate.
fn writer_meets_a_collector(early_release: bool, keep_gate: bool) {
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    if early_release {
        enable_early_release(&home);
    }
    let v1 = superseded_unit_of_a(&mut controller, &p, &home);
    let pkg = v1.parent().unwrap().to_path_buf();
    let builder = controller.spawn(rebuild_of_a(&p, &home));
    let pid = builder.pid;
    if early_release {
        let released = controller.until(pid, "PackageGcReleasedEarly", "a", "compile");
        let mut units = fs::read_dir(&pkg)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir() && *path != v1);
        let v2 = units.next().unwrap();
        assert_eq!(units.next(), None);
        observer(&v2.join(".cargo-gc-pin.lock"), true);
        observer(&pkg.join(".cargo-gc-lock"), false);
        let gate = v2.join(".cargo-unit-write-lock");
        assert!(gate.is_file());
        if !keep_gate {
            fs::remove_file(gate).unwrap();
        }
        released.resume(0);
    }
    let ready = controller.until(pid, "ReadyToRun", "a", "compile");
    let v2 = ready.lock().parent().unwrap().to_path_buf();

    if !early_release {
        // The collector cannot even start on this package.
        observer(&pkg.join(".cargo-gc-lock"), true);
        collect_everything(&mut controller, &p, &gc, &home, &pkg);
        assert!(v1.is_dir() && v2.is_dir());
        ready.resume(0);
        success(builder.wait(&mut controller));
        run_binary(&p.bin("consumer-b"), b"v2 A\n");
        return;
    }

    // The order of `remove` in the collector.
    let package = hold_exclusive(&pkg.join(".cargo-gc-lock"));
    let gate = keep_gate.then(|| hold_exclusive(&v2.join(".cargo-unit-write-lock")));
    let unit = hold_exclusive(&v2.join(".lock"));
    observer(&v2.join(".cargo-gc-pin.lock"), true);
    ready.resume(0);

    if !keep_gate {
        // Without the gate file of the early release, the builder gets a new
        // gate the collector never saw and cannot get the unit lock.
        let exit = builder.wait(&mut controller);
        assert!(!exit.status.success(), "{exit:?}");
        assert!(
            exit.stderr
                .contains("cannot acquire shared unit lock while owning writer gate"),
            "{exit:?}"
        );
        return;
    }

    let waiting = controller.until(pid, "WaitingWriter", "a", "compile");
    assert!(
        !controller
            .history
            .iter()
            .any(|event| event["pid"] == pid && event["phase"] == "FatalConflict")
    );
    // The order `remove` releases in: the reverse of the one it locked in.
    drop(unit);
    drop(gate);
    drop(package);

    // The real collector now passes: it takes the superseded sibling and leaves
    // the pinned unit.
    collect_everything(&mut controller, &p, &gc, &home, &pkg);
    assert!(!v1.exists());
    for file in [".cargo-gc-pin.lock", ".cargo-unit-write-lock", ".lock"] {
        assert!(v2.join(file).is_file(), "{file}");
    }
    waiting.resume(0);
    success(builder.wait(&mut controller));
    run_binary(&p.bin("consumer-b"), b"v2 A\n");
}

#[cargo_test]
fn early_release_writer_waits_for_a_collector_holding_the_unit_lock() {
    writer_meets_a_collector(true, true);
}

/// Control for the test above: it does detect the conflict the early creation
/// of writer gates prevents.
#[cargo_test]
fn early_release_writer_conflicts_with_a_collector_without_a_gate_file() {
    writer_meets_a_collector(true, false);
}

#[cargo_test]
fn package_lock_keeps_a_collector_away_from_a_queued_writer() {
    writer_meets_a_collector(false, true);
}

#[cargo_test]
fn early_release_keeps_units_until_tests_and_doctests_have_run() {
    let (p, _, gc) = abba_fixture();
    p.change_file(
        "aux/src/lib.rs",
        r##"
        /// ```
        /// assert_eq!(aux::value(), "aux");
        /// ```
        pub fn value() -> &'static str { "aux" }

        #[test]
        fn waits_for_the_collector() {
            use std::io::{BufRead, Write};
            unsafe extern "C" { fn getppid() -> i32; }
            let path = std::env::var_os("__CARGO_TEST_UNIT_LOCK_SOCKET").unwrap();
            let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
            let owner = unsafe { getppid() };
            writeln!(socket, r#"{{"pid":{owner},"phase":"TestRunning","package":"aux","mode":"test","target":"aux","lock":""}}"#).unwrap();
            std::io::BufReader::new(socket).read_line(&mut String::new()).unwrap();
        }
        "##,
    );
    fs::create_dir_all(p.root().join("aux/tests")).unwrap();
    fs::write(
        p.root().join("aux/tests/t.rs"),
        "#[test] fn links() { assert_eq!(aux::value(), \"aux\"); }",
    )
    .unwrap();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    enable_early_release(&home);
    let mut command = fork_command(&p, &p.root(), &home, "test -p aux -j2", "A");
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let builder = controller.spawn(command);
    let ready = controller.until(builder.pid, "ReadyToRun", "aux", "compile");
    let pkg = ready
        .lock()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    ready.resume(0);
    // The build is over; the integration test and the doctest are still to run.
    let running = controller.until(builder.pid, "TestRunning", "aux", "test");
    collect_everything(&mut controller, &p, &gc, &home, &pkg);
    running.resume(0);
    let exit = builder.wait(&mut controller);
    assert!(exit.stdout.contains("test links ... ok"), "{exit:?}");
    assert!(exit.stderr.contains("Doc-tests aux"), "{exit:?}");
    success(exit);
}

/// Without fine-grained locking the build holds the profile exclusively, so it
/// is stopped in a build script and keeps its package locks.
#[cargo_test]
fn early_release_without_fine_grain_locking_keeps_package_locks() {
    stop_without_fine_grain_locking(true);
}

#[cargo_test]
fn no_gc_locks_without_fine_grain_locking() {
    stop_without_fine_grain_locking(false);
}

fn stop_without_fine_grain_locking(early_release: bool) {
    let (p, _, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    if early_release {
        enable_early_release(&home);
    }
    let mut command = fork_command(&p, &p.root(), &home, "build -p active -j1", "A");
    command
        .env("__CARGO_TEMPORARY_FINE_GRAIN_LOCKING_OPT_OUT", "1")
        .env("CARGO_BUILD_GC_FREQUENCY", "never")
        .env(
            "__CARGO_TEST_ACTIVE_CHILD_SOCKET",
            controller.dir.path().join("events"),
        );
    let builder = controller.spawn(command);
    let running = controller.until(builder.pid, "ActiveChild", "active", "run-build-script");
    let pkg = fs::read_dir(home.join("targets"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("debug/build/active"))
        .find(|path| path.is_dir())
        .unwrap();
    let units: Vec<PathBuf> = fs::read_dir(&pkg)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    // The build script, its run and the library.
    assert_eq!(units.len(), 3, "{units:?}");
    if early_release {
        observer(&pkg.join(".cargo-gc-lock"), true);
        for unit in &units {
            observer(&unit.join(".cargo-gc-pin.lock"), true);
        }
        collect_everything(&mut controller, &p, &gc, &home, &pkg);
        assert!(units.iter().all(|unit| unit.is_dir()));
    } else {
        // No collector runs here: nothing protects these units in this mode.
        assert!(!pkg.join(".cargo-gc-lock").exists());
        assert!(
            units
                .iter()
                .all(|unit| !unit.join(".cargo-gc-pin.lock").exists())
        );
    }
    assert!(
        !controller
            .history
            .iter()
            .any(|event| event["phase"] == "PackageGcReleasedEarly" && event["package"] == "active")
    );
    running.resume(0);
    success(builder.wait(&mut controller));
}

#[cargo_test]
fn early_release_mode_is_fixed_when_cargo_starts() {
    let (p, wt, gc) = abba_fixture();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("home");
    enable_early_release(&home);
    let mut command = fork_command(&p, &p.root(), &home, "build -p a -j1", "A");
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let first = controller.spawn(command);
    let first_ready = controller.until(first.pid, "ReadyToRun", "a", "compile");
    let a = first_ready.lock().parent().unwrap().to_path_buf();

    fs::remove_file(early_release_marker(&home)).unwrap();
    // Another worktree: the first build holds this one's artifact directory.
    let mut command = fork_command(&p, &wt, &home, "build -p b -j1", "A");
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let second = controller.spawn(command);
    let second_ready = controller.until(second.pid, "ReadyToRun", "b", "compile");
    let b = second_ready.lock().parent().unwrap().to_path_buf();

    observer(&a.parent().unwrap().join(".cargo-gc-lock"), false);
    observer(&a.join(".cargo-gc-pin.lock"), true);
    observer(&b.parent().unwrap().join(".cargo-gc-lock"), true);
    assert!(!b.join(".cargo-gc-pin.lock").exists());
    first_ready.resume(0);
    second_ready.resume(0);
    success(first.wait(&mut controller));
    success(second.wait(&mut controller));

    // The files an early-release build leaves do not keep a later GC away.
    assert!(a.join(".cargo-gc-pin.lock").is_file());
    assert!(a.join(".cargo-unit-write-lock").is_file());
    collect_everything(&mut controller, &p, &gc, &home, a.parent().unwrap());
    assert!(!a.exists() && !b.exists());
}

#[expect(
    clippy::disallowed_methods,
    reason = "this stands in for a collector's OS locks independently of Cargo guards"
)]
fn hold_exclusive(path: &Path) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.try_lock().unwrap();
    file
}

fn abba_fixture() -> (Project, PathBuf, PathBuf) {
    let p = git::new("foo", |p| {
        p.file(
            "Cargo.toml",
            "[workspace]\nmembers=['a','b','aux','active','consumer-a','consumer-b','gc-driver']\nresolver='3'\n",
        )
        .file(".gitignore", "target/\n")
        .file(
            "a/Cargo.toml",
            "[package]\nname='a'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("a/src/lib.rs", "pub fn mode() -> &'static str { option_env!(\"INV_MODE\").unwrap() }")
        .file(
            "b/Cargo.toml",
            "[package]\nname='b'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("b/src/lib.rs", "pub fn mode() -> &'static str { option_env!(\"INV_MODE\").unwrap() }")
        .file(
            "aux/Cargo.toml",
            "[package]\nname='aux'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("aux/src/lib.rs", "pub fn value() -> &'static str { \"aux\" }")
        .file(
            "active/Cargo.toml",
            "[package]\nname='active'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("active/src/lib.rs", "pub fn value() {}")
        .file(
            "active/build.rs",
            r#"
            fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let Some(path) = std::env::var_os("__CARGO_TEST_ACTIVE_CHILD_SOCKET") else { return };
                use std::io::{BufRead, Write};
                unsafe extern "C" { fn getppid() -> i32; }
                let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
                let owner = unsafe { getppid() };
                writeln!(socket, "{{\"pid\":{owner},\"child_pid\":{},\"phase\":\"ActiveChild\",\"package\":\"active\",\"mode\":\"run-build-script\",\"target\":\"active\",\"lock\":\"\"}}", std::process::id()).unwrap();
                let mut reply = String::new();
                std::io::BufReader::new(socket).read_line(&mut reply).unwrap();
                println!("cargo:rustc-env=CHILD_FINISHED=yes");
            }
            "#,
        )
        .file(
            "consumer-a/Cargo.toml",
            "[package]\nname='consumer-a'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na={path='../a'}\nb={path='../b'}\naux={path='../aux'}\nactive={path='../active'}\n",
        )
        .file(
            "consumer-a/src/main.rs",
            "fn main() { active::value(); println!(\"{} {} {}\", a::mode(), b::mode(), aux::value()); }",
        )
        .file(
            "consumer-b/Cargo.toml",
            "[package]\nname='consumer-b'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na={path='../a'}\nb={path='../b'}\n",
        )
        .file(
            "consumer-b/src/main.rs",
            "fn main() { println!(\"{} {}\", a::mode(), b::mode()); }",
        )
        .file(
            "gc-driver/Cargo.toml",
            "[package]\nname='gc-driver'\nversion='0.1.0'\nedition='2024'\n",
        )
        .file("gc-driver/src/main.rs", "fn main() {}")
    });
    let repo = git2::Repository::open(p.root()).unwrap();
    let wt = paths::root().join("wt");
    let gc = paths::root().join("gc-wt");
    repo.worktree("wt", &wt, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();
    repo.worktree("gc-wt", &gc, Some(&git2::WorktreeAddOptions::new()))
        .unwrap();
    (p, wt, gc)
}

fn planning_lock(controller: &Controller, pid: u32, package: &str, phase: &str) -> PathBuf {
    controller
        .history
        .iter()
        .find(|e| e["pid"] == pid && e["package"] == package && e["phase"] == phase)
        .unwrap_or_else(|| {
            panic!(
                "no retained reader for {pid}/{package}: {:?}",
                controller.history
            )
        })["lock"]
        .as_str()
        .unwrap()
        .into()
}

fn assert_packages_precede_units(controller: &Controller, pid: u32) {
    let events: Vec<_> = controller
        .history
        .iter()
        .filter(|event| event["pid"] == pid)
        .collect();
    let first_unit = events
        .iter()
        .position(|event| event["phase"] == "PlanningShared")
        .unwrap();
    let packages: Vec<_> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event["phase"] == "PackageGcAcquired")
        .map(|(index, event)| {
            assert!(index < first_unit, "all packages must precede every unit");
            PathBuf::from(event["lock"].as_str().unwrap())
        })
        .collect();
    assert!(packages.len() >= 3, "{packages:?}");
    assert!(packages.windows(2).all(|pair| pair[0] < pair[1]));
    for event in events {
        if event["phase"] == "PlanningShared" {
            let unit = Path::new(event["lock"].as_str().unwrap());
            let package = unit
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(".cargo-gc-lock");
            assert!(packages.contains(&package), "{package:?}");
        }
    }
}

fn run_binary(path: &Path, expected: &[u8]) {
    let output = Command::new(path).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, expected);
}

#[cargo_test]
fn abba_selects_one_victim_releases_locks_and_survives_concurrent_gc() {
    use std::os::unix::fs::MetadataExt as _;
    let mut controller = Controller::new();
    let home = controller.dir.path().join("cargo-home");
    let (p, wt, gc) = abba_fixture();
    for (package, mode) in [("a", "A"), ("b", "B"), ("aux", "A")] {
        let output = fork_command(&p, &p.root(), &home, &format!("build -p {package}"), mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let victim = controller.spawn(fork_command(
        &p,
        &p.root(),
        &home,
        "build -p consumer-a -j1 --keep-going",
        "A",
    ));
    let victim_ready = controller.until(victim.pid, "ReadyToRun", "b", "compile");
    let survivor = controller.spawn(fork_command(&p, &wt, &home, "build -p consumer-b -j1", "B"));
    let survivor_ready = controller.until(survivor.pid, "ReadyToRun", "a", "compile");
    assert_packages_precede_units(&controller, victim.pid);
    assert_packages_precede_units(&controller, survivor.pid);
    let a_reader = planning_lock(&controller, victim.pid, "a", "PlanningFresh");
    let b_reader = planning_lock(&controller, survivor.pid, "b", "PlanningFresh");
    let auxiliary = planning_lock(&controller, victim.pid, "aux", "PlanningFresh");
    assert_eq!(victim_ready.lock(), b_reader);
    assert_eq!(survivor_ready.lock(), a_reader);
    let package_lock = auxiliary
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".cargo-gc-lock");
    let package_inode = fs::metadata(&package_lock).unwrap().ino();
    let queued = planning_lock(&controller, victim.pid, "consumer-a", "PlanningShared");
    let queued_inode = fs::metadata(&queued).unwrap().ino();
    let queued_package = queued
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".cargo-gc-lock");
    let queued_package_inode = fs::metadata(&queued_package).unwrap().ino();
    observer(&queued, false);
    observer(&queued_package, true);
    observer(&auxiliary, true);
    observer(&package_lock, true);
    victim_ready.resume(0);
    let victim_conflict = controller.until(victim.pid, "ConflictingReaders", "b", "compile");
    survivor_ready.resume(0);
    let survivor_conflict = controller.until(survivor.pid, "ConflictingReaders", "a", "compile");
    // Both EX attempts failed, neither retains a gate while waiting, and the
    // opposite process still retains the corresponding unit's SH.
    for unit in [&a_reader, &b_reader] {
        observer(unit, true);
        observer(
            &unit.parent().unwrap().join(".cargo-unit-write-lock"),
            false,
        );
    }
    let mut gc_command = fork_command(&p, &gc, &home, "build -p gc-driver", "GC");
    gc_command
        .env("CARGO_BUILD_GC_FREQUENCY", "always")
        .env("CARGO_BUILD_GC_MAX_UNUSED", "0 seconds")
        .env("CARGO_BUILD_GC_MAX_SIZE", "0");
    let collector = controller.spawn(gc_command);
    success(collector.wait(&mut controller));
    assert_eq!(fs::metadata(&queued).unwrap().ino(), queued_inode);
    assert_eq!(
        fs::metadata(&queued_package).unwrap().ino(),
        queued_package_inode
    );
    observer(&queued_package, true);
    assert_eq!(fs::metadata(&package_lock).unwrap().ino(), package_inode);
    observer(&auxiliary, true);
    victim_conflict.resume(2_000);
    let failed = victim.wait(&mut controller);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(
        failed
            .stderr
            .contains("timed out waiting for conflicting readers"),
        "{failed:?}"
    );
    assert!(
        failed.stderr.contains("worktree") && failed.stderr.contains("retrying"),
        "{failed:?}"
    );
    // Only the victim used aux. Its package and unit locks must be available
    // while the survivor is still alive, not merely after both processes exit.
    observer(&auxiliary, false);
    observer(&package_lock, false);
    survivor_conflict.resume(0);
    let writing = controller.until(survivor.pid, "WriterAcquired", "a", "compile");
    assert_eq!(writing.lock(), a_reader);
    writing.resume(0);
    success(survivor.wait(&mut controller));
    run_binary(&wt.join("target/debug/consumer-b"), b"B B\n");
    let rerun = fork_command(&p, &p.root(), &home, "build -p consumer-a -j1", "A")
        .output()
        .unwrap();
    assert!(rerun.status.success(), "{rerun:?}");
    run_binary(&p.bin("consumer-a"), b"A A aux\n");
    for path in lock_paths(&home.join("targets")) {
        observer(&path, false);
    }
    assert_eq!(fs::metadata(package_lock).unwrap().ino(), package_inode);
}

#[cargo_test]
fn fatal_conflict_keeps_active_child_protected_even_with_keep_going() {
    let mut controller = Controller::new();
    let home = controller.dir.path().join("cargo-home");
    let (p, wt, _) = abba_fixture();
    for (package, mode) in [("a", "A"), ("b", "B"), ("aux", "A")] {
        let output = fork_command(&p, &p.root(), &home, &format!("build -p {package}"), mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let mut command = fork_command(
        &p,
        &p.root(),
        &home,
        "build -p consumer-a -j2 --keep-going",
        "A",
    );
    command.env(
        "__CARGO_TEST_ACTIVE_CHILD_SOCKET",
        controller.dir.path().join("events"),
    );
    let victim = controller.spawn(command);
    let victim_pid = victim.pid;
    // Hold b's ready event while allowing the active build-script executable
    // to compile. Neither dirty leaf may run before the opposing reader exists.
    let mut b_ready = None;
    let mut active_ready = None;
    while b_ready.is_none() || active_ready.is_none() {
        match controller.rx.recv().unwrap() {
            Notice::Event(event) => {
                controller.history.push(event.data.clone());
                match (
                    event.text("phase"),
                    event.text("package"),
                    event.text("mode"),
                ) {
                    ("ReadyToRun", "b", _) => b_ready = Some(event),
                    ("ReadyToRun", "active", "run-build-script") => active_ready = Some(event),
                    _ => event.resume(0),
                }
            }
            Notice::Exit(_, exit) => panic!("victim exited during planning: {exit:?}"),
        }
    }
    let survivor = controller.spawn(fork_command(&p, &wt, &home, "build -p consumer-b -j1", "B"));
    let survivor_ready = controller.until(survivor.pid, "ReadyToRun", "a", "compile");
    active_ready.unwrap().resume(0);
    let writing = controller.until(victim.pid, "WriterAcquired", "active", "run-build-script");
    let active_unit = writing.lock();
    let active_gate = active_unit.parent().unwrap().join(".cargo-unit-write-lock");
    let active_package = active_unit
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".cargo-gc-lock");
    writing.resume(0);
    let child = controller.until(victim.pid, "ActiveChild", "active", "run-build-script");
    let child_pid = child.data["child_pid"].as_u64().unwrap() as i32;
    b_ready.unwrap().resume(0);
    let victim_conflict = controller.until(victim.pid, "ConflictingReaders", "b", "compile");
    survivor_ready.resume(0);
    let survivor_conflict = controller.until(survivor.pid, "ConflictingReaders", "a", "compile");
    victim_conflict.resume(2_000);
    let fatal = controller.until(victim.pid, "FatalConflict", "b", "compile");
    for path in [&active_unit, &active_gate, &active_package] {
        observer(path, true);
    }
    fatal.resume(0);
    child.resume(0);
    let failed = victim.wait(&mut controller);
    assert!(!failed.status.success(), "{failed:?}");
    assert_eq!(
        unsafe { libc::kill(child_pid, 0) },
        -1,
        "child must be reaped"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    for path in [&active_unit, &active_gate, &active_package] {
        observer(path, false);
    }
    let fatal_index = controller
        .history
        .iter()
        .position(|e| e["pid"] == victim_pid && e["phase"] == "FatalConflict")
        .unwrap();
    assert!(
        !controller.history[fatal_index + 1..]
            .iter()
            .any(|e| e["pid"] == victim_pid && e["phase"] == "ReadyToRun"),
        "no new jobs after fatal cancellation"
    );
    survivor_conflict.resume(0);
    success(survivor.wait(&mut controller));
    for path in lock_paths(&home.join("targets")) {
        observer(&path, false);
    }
}

#[cargo_test]
fn failed_final_shared_validation_does_not_publish_success_or_repeat_work() {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(false, &shared);
    let counter = controller.dir.path().join("count");
    let wrapper = controller.dir.path().join("wrapper");
    fs::write(
        &wrapper,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$COUNTER\"\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let command = || {
        let mut command = native_command(&p, "target-one");
        command
            .arg("--message-format=json")
            .env("RUSTC_WRAPPER", &wrapper)
            .env("COUNTER", &counter);
        command
    };
    let build = controller.spawn(command());
    let gap = controller.until(build.pid, "DowngradeGap", "probe", "compile");
    let unit = gap.lock();
    let fingerprint = walkdir::WalkDir::new(unit.parent().unwrap())
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "lib-probe")
        .unwrap()
        .into_path();
    fs::write(&fingerprint, "").unwrap();
    gap.resume(0);
    let failed = build.wait(&mut controller);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(
        failed.stderr.contains("changed while finalizing"),
        "{failed:?}"
    );
    let messages: Vec<Value> = failed
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        !messages
            .iter()
            .any(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "probe")
    );
    assert!(
        messages
            .iter()
            .any(|m| m["reason"] == "build-finished" && m["success"] == false)
    );
    let count = || {
        fs::read_to_string(&counter)
            .unwrap()
            .lines()
            .filter(|line| line.contains("--crate-name probe "))
            .count()
    };
    assert_eq!(count(), 1, "the consumed work must not be invoked again");
    for path in lock_paths(&shared) {
        observer(&path, false);
    }
    let rerun = command().output().unwrap();
    assert!(rerun.status.success(), "{rerun:?}");
    assert_eq!(
        count(),
        2,
        "an incomplete fingerprint must rebuild on retry"
    );
    run_binary(&p.root().join("target-one/debug/consumer"), b"A\n");
}

#[cargo_test]
fn compiler_failure_releases_writer_and_never_reuses_unfinished_fingerprint() {
    let mut controller = Controller::new();
    let shared = paths::root().join("shared-build");
    let p = writer_fixture(false, &shared);
    fs::write(
        p.root().join("probe/src/lib.rs"),
        "compile_error!(\"intentional failure\");",
    )
    .unwrap();
    let first = controller.spawn(native_command(&p, "target-one"));
    let ready = controller.until(first.pid, "ReadyToRun", "probe", "compile");
    let second = controller.spawn(native_command(&p, "target-two"));
    let second_ready = controller.until(second.pid, "ReadyToRun", "probe", "compile");
    ready.resume(0);
    let writing = controller.until(first.pid, "WriterAcquired", "probe", "compile");
    let unit = writing.lock();
    second_ready.resume(0);
    let waiter = controller.until(second.pid, "WaitingWriter", "probe", "compile");
    writing.resume(0);
    let failed = first.wait(&mut controller);
    assert!(
        !failed.status.success() && failed.stderr.contains("intentional failure"),
        "{failed:?}"
    );
    observer(&unit, false);
    observer(
        &unit.parent().unwrap().join(".cargo-unit-write-lock"),
        false,
    );
    let fingerprint = walkdir::WalkDir::new(unit.parent().unwrap())
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.file_name() == "lib-probe")
        .unwrap()
        .into_path();
    assert!(fs::read(&fingerprint).unwrap().is_empty());
    waiter.resume(10_000);
    let retry = controller.until(second.pid, "WriterAcquired", "probe", "compile");
    assert_eq!(retry.lock(), unit);
    retry.resume(0);
    let failed = second.wait(&mut controller);
    assert!(
        !failed.status.success() && failed.stderr.contains("intentional failure"),
        "{failed:?}"
    );
    assert!(
        !controller
            .history
            .iter()
            .any(|e| e["phase"] == "FreshReuse")
    );
    for path in lock_paths(&shared) {
        observer(&path, false);
    }
    fs::write(
        p.root().join("probe/src/lib.rs"),
        "pub fn value() -> &'static str { option_env!(\"INV_MODE\").unwrap() }",
    )
    .unwrap();
    let rerun = native_command(&p, "target-one").output().unwrap();
    assert!(rerun.status.success(), "{rerun:?}");
    run_binary(&p.root().join("target-one/debug/consumer"), b"A\n");
}

#[cargo_test]
fn pipelining_notifies_metadata_before_validated_completion() {
    let mut controller = Controller::new();
    let p = writer_fixture(false, &paths::root().join("shared-build"));
    fs::write(
        p.root().join("Cargo.toml"),
        "[package]\nname='consumer'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nmiddle={path='middle'}\n[workspace]\n",
    ).unwrap();
    fs::create_dir_all(p.root().join("middle/src")).unwrap();
    fs::write(
        p.root().join("middle/Cargo.toml"),
        "[package]\nname='middle'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nprobe={path='../probe'}\n",
    ).unwrap();
    fs::write(
        p.root().join("middle/src/lib.rs"),
        "pub fn value() -> &'static str { probe::value() }",
    )
    .unwrap();
    fs::write(
        p.root().join("src/main.rs"),
        "fn main() { println!(\"{}\", middle::value()); }",
    )
    .unwrap();
    let command = || {
        let mut command = native_command(&p, "target-one");
        command.arg("--message-format=json");
        command
    };
    let build = controller.spawn(command());
    let pid = build.pid;
    let metadata = controller.until(pid, "MetadataProduced", "probe", "compile");
    let unit = metadata.lock();
    observer(&unit, true);
    metadata.resume(0);
    let finished_work = controller.until(pid, "WorkFinished", "probe", "compile");
    let files: Vec<_> = walkdir::WalkDir::new(unit.parent().unwrap())
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(
        files
            .iter()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "rlib"))
    );
    assert!(
        files
            .iter()
            .any(|e| e.file_name() == "lib-probe" && e.metadata().unwrap().len() > 0)
    );
    if !controller
        .history
        .iter()
        .any(|e| e["pid"] == pid && e["phase"] == "ReadyToRun" && e["package"] == "middle")
    {
        controller
            .until(pid, "ReadyToRun", "middle", "compile")
            .resume(0);
    }
    assert!(
        !controller
            .history
            .iter()
            .any(|e| e["pid"] == pid && e["phase"] == "JobCompleted" && e["package"] == "probe")
    );
    observer(&unit.parent().unwrap().join(".cargo-unit-write-lock"), true);
    finished_work.resume(0);
    success(build.wait(&mut controller));
    let index = |phase: &str, package: &str| {
        controller
            .history
            .iter()
            .position(|e| e["pid"] == pid && e["phase"] == phase && e["package"] == package)
            .unwrap()
    };
    assert!(index("MetadataProduced", "probe") < index("WorkFinished", "probe"));
    assert!(index("WorkFinished", "probe") < index("SharedValidated", "probe"));
    assert!(index("SharedValidated", "probe") < index("JobCompleted", "probe"));
    assert!(index("ReadyToRun", "middle") < index("JobCompleted", "probe"));
    let start = controller.history.len();
    let replay = controller.spawn(command());
    let exit = replay.wait(&mut controller);
    assert!(exit.status.success(), "{exit:?}");
    assert!(
        !controller.history[start..]
            .iter()
            .any(|e| e["phase"] == "WriterAcquired")
    );
    let artifacts: Vec<Value> = exit
        .stdout
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|m| m["reason"] == "compiler-artifact")
        .collect();
    let mut targets: Vec<_> = artifacts
        .iter()
        .map(|m| m["target"]["name"].as_str().unwrap())
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, ["consumer", "middle", "probe"]);
    for artifact in &artifacts {
        let root = match artifact["target"]["name"].as_str().unwrap() {
            "consumer" => p.root(),
            package => p.root().join(package),
        };
        assert_eq!(
            artifact["manifest_path"],
            root.join("Cargo.toml").to_str().unwrap()
        );
        assert!(!artifact["filenames"].as_array().unwrap().is_empty());
    }
    assert!(artifacts.iter().all(|m| m["fresh"] == true));
    run_binary(&p.root().join("target-one/debug/consumer"), b"A\n");
}

#[cfg(target_os = "linux")]
#[cargo_test]
#[ignore = "manual diagnostic: set CARGO_UNIT_LOCK_BASELINE_BIN to an unmodified baseline Cargo"]
fn baseline_abba_kernel_wait_graph() {
    use std::os::unix::fs::MetadataExt as _;
    let baseline = std::env::var_os("CARGO_UNIT_LOCK_BASELINE_BIN").unwrap();
    let mut controller = Controller::new();
    let home = controller.dir.path().join("cargo-home");
    let (p, wt, _) = abba_fixture();
    let command = |cwd: &Path, args: &str, mode: &str| {
        let original = fork_command(&p, cwd, &home, args, mode);
        let mut command = Command::new(&baseline);
        command.args(original.get_args()).current_dir(cwd);
        for (key, value) in original.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    };
    for (package, mode) in [("a", "A"), ("b", "B"), ("aux", "A"), ("active", "A")] {
        let output = command(&p.root(), &format!("build -p {package}"), mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let shim = controller.dir.path().join("flock-hook.so");
    let source = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("crates/cargo-test-support/fixtures/unit-lock-flock-hook.c");
    let compiled = Command::new("cc")
        .args(["-shared", "-fPIC", "-O2", "-o"])
        .arg(&shim)
        .arg(source)
        .arg("-ldl")
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let mut first_command = command(&p.root(), "build -p consumer-a -j1", "A");
    first_command.env("LD_PRELOAD", &shim);
    let first = controller.spawn(first_command);
    let first_ex = controller.until(first.pid, "BaselineEX", "b", "compile");
    let mut second_command = command(&wt, "build -p consumer-b -j1", "B");
    second_command.env("LD_PRELOAD", &shim);
    let second = controller.spawn(second_command);
    let second_ex = controller.until(second.pid, "BaselineEX", "a", "compile");
    let a_inode = fs::metadata(second_ex.lock()).unwrap().ino();
    let b_inode = fs::metadata(first_ex.lock()).unwrap().ino();
    first_ex.resume(0);
    second_ex.resume(0);
    // The unmodified binary cannot signal after entering blocking flock.
    // Linux's lock table is the authoritative external observation instead.
    // Polling has no elapsed-time assertion; the child watchdog is cleanup only.
    loop {
        let table = fs::read_to_string("/proc/locks").unwrap();
        let entries: Vec<_> = table
            .lines()
            .filter_map(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                let i = fields.iter().position(|s| *s == "FLOCK")?;
                Some((
                    line,
                    fields.get(i + 3)?.parse::<u32>().ok()?,
                    fields.get(i + 4)?.rsplit(':').next()?.parse::<u64>().ok()?,
                    fields.contains(&"->"),
                    *fields.get(i + 2)?,
                ))
            })
            .collect();
        let lock = |pid, inode, waiting, mode| {
            entries
                .iter()
                .any(|entry| (entry.1, entry.2, entry.3, entry.4) == (pid, inode, waiting, mode))
        };
        if lock(first.pid, a_inode, false, "READ")
            && lock(first.pid, b_inode, true, "WRITE")
            && lock(second.pid, b_inode, false, "READ")
            && lock(second.pid, a_inode, true, "WRITE")
        {
            eprintln!("BASELINE_ABBA_KERNEL_WAIT_GRAPH");
            for entry in entries
                .iter()
                .filter(|e| e.1 == first.pid || e.1 == second.pid)
            {
                eprintln!("{}", entry.0);
            }
            break;
        }
        match controller.rx.try_recv() {
            Ok(Notice::Exit(pid, exit)) => panic!("baseline {pid} exited before cycle: {exit:?}"),
            Ok(Notice::Event(event)) => event.resume(0),
            Err(mpsc::TryRecvError::Empty) => thread::yield_now(),
            Err(error) => panic!("{error}"),
        }
    }
    // The cycle, not a lack-of-progress timeout, proved the old deadlock.
    drop(first);
    drop(second);
    for path in lock_paths(&home.join("targets")) {
        observer(&path, false);
    }
}

// Compatibility regressions run the real fork defaults, including content keys,
// with each test's isolated Cargo home (never the developer's shared pool).
fn compatibility_cargo(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut exec = p.cargo(args);
    exec.env_remove("__CARGO_FORK_DEFAULTS_OPT_OUT");
    exec
}

#[cargo_test]
fn legacy_probe_preserves_bindeps_configuration() {
    use cargo_test_support::paths::CargoPathExt as _;
    let p = project()
        .file("Cargo.toml", r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"
            [build-dependencies]
            tool = { path = "tool", artifact = "bin" }
            [workspace]
        "#)
        .file("src/lib.rs", "pub fn foo() {}")
        .file("build.rs", r#"fn main() { assert!(std::path::Path::new(&std::env::var_os("CARGO_BIN_FILE_TOOL").unwrap()).is_file()); }"#)
        .file("tool/Cargo.toml", r#"[package]
            name = "tool"
            version = "0.1.0"
            edition = "2021"
        "#)
        .file("tool/src/main.rs", "fn main() {}")
        .build();
    for _ in 0..2 {
        compatibility_cargo(&p, "build -Zbindeps")
            .masquerade_as_nightly_cargo(&["bindeps"])
            .run();
    }
    p.root().move_into_the_past();
    p.change_file("build.rs", r#"fn main() { assert!(std::path::Path::new(&std::env::var_os("CARGO_BIN_FILE_TOOL").unwrap()).is_file()); /* touched */ }"#);
    compatibility_cargo(&p, "build -Zbindeps")
        .masquerade_as_nightly_cargo(&["bindeps"])
        .run();
}

#[cargo_test]
fn legacy_probe_preserves_cli_registry_configuration() {
    use cargo_test_support::registry::{Package, RegistryBuilder};
    let registry = RegistryBuilder::new()
        .alternative()
        .no_configure_registry()
        .build();
    Package::new("dep", "1.0.0").alternative(true).publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            dep = { version = "1.0.0", registry = "test-registry" }
        "#,
        )
        .file("src/lib.rs", "pub fn foo() {}")
        .file("build.rs", "fn main() {}")
        .build();
    let config = format!(
        "registries.test-registry.index={:?}",
        registry.index_url().as_str()
    );
    for _ in 0..2 {
        compatibility_cargo(&p, "build")
            .arg("--config")
            .arg(&config)
            .run();
    }
}

#[cargo_test]
fn fixing_sources_completes_without_publishing_the_old_content_key() {
    let original = "pub fn foo() -> i32 { let mut x = 1; x }";
    let p = project().file("src/lib.rs", original).build();
    compatibility_cargo(&p, "fix --allow-no-vcs --lib").run();
    assert!(!p.read_file("src/lib.rs").contains("let mut x"));
    compatibility_cargo(&p, "build --lib").run();
    let output = compatibility_cargo(&p, "build --lib --message-format=json")
        .build_command()
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let artifacts: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|m| m["reason"] == "compiler-artifact")
        .collect();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0]["target"]["name"], "foo");
    assert_eq!(artifacts[0]["fresh"], true);
    // The original source hashes to the key cargo fix ran under. Its fixed
    // check output must not be reusable from that pre-edit content key.
    p.change_file("src/lib.rs", original);
    compatibility_cargo(&p, "check --lib")
        .with_stderr_contains("[WARNING] variable does not need to be mutable")
        .run();
}

/// Builds the library and checks that its rlib exists: rlibs are not uplifted
/// to the target directory, so the compiler artifact names where it is.
fn assert_rlib_built(p: &Project) {
    let output = compatibility_cargo(p, "build --lib --message-format=json")
        .build_command()
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let rlibs: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|m| m["reason"] == "compiler-artifact")
        .flat_map(|m| m["filenames"].as_array().unwrap().clone())
        .filter_map(|f| f.as_str().map(str::to_owned))
        .filter(|f| f.ends_with(".rlib"))
        .collect();
    assert_eq!(rlibs.len(), 1, "{rlibs:?}");
    assert!(Path::new(&rlibs[0]).is_file(), "{rlibs:?}");
}

#[cargo_test]
fn print_cfg_completes_and_is_not_reused_as_a_compilation() {
    let p = project().file("src/lib.rs", "pub fn foo() {} ").build();
    for _ in 0..2 {
        compatibility_cargo(&p, "rustc --lib -- --print=cfg")
            .with_stdout_contains("target_arch=\"[..]\"")
            .run();
    }
    assert_rlib_built(&p);
}

#[cargo_test]
fn unpretty_completes_and_is_not_reused_as_a_compilation() {
    let p = project().file("src/lib.rs", "pub fn foo() {} ").build();
    for _ in 0..2 {
        compatibility_cargo(&p, "rustc --lib -- -Zunpretty=expanded")
            .env("RUSTC_BOOTSTRAP", "1")
            .with_stdout_contains("pub fn foo() {}")
            .run();
    }
    assert_rlib_built(&p);
}

#[cargo_test]
fn raw_rustdoc_json_completes_and_does_not_reuse_html_fingerprint() {
    let p = project().file("src/lib.rs", "pub fn foo() {} ").build();
    for _ in 0..2 {
        // Prove the invocation ran again, not merely that an old JSON remains.
        let json = p.root().join("target/doc/foo.json");
        if json.exists() {
            fs::remove_file(&json).unwrap();
        }
        compatibility_cargo(
            &p,
            "rustdoc --lib -- -Zunstable-options --output-format=json",
        )
        .env("RUSTC_BOOTSTRAP", "1")
        .run();
        let document: Value = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
        assert!(document["index"].is_object());
    }
    compatibility_cargo(&p, "doc --lib --no-deps").run();
    assert!(p.root().join("target/doc/foo/index.html").is_file());
}

#[cargo_test]
fn fixing_sources_without_content_keys_still_validates_completion() {
    let p = project()
        .file("src/lib.rs", "pub fn foo() -> i32 { let mut x = 1; x }")
        .build();
    compatibility_cargo(&p, "fix --allow-no-vcs --lib")
        .env("CARGO_SHARE_WORKSPACE_UNITS", "0")
        .run();
    assert!(!p.read_file("src/lib.rs").contains("let mut x"));
    compatibility_cargo(&p, "build --lib")
        .env("CARGO_SHARE_WORKSPACE_UNITS", "0")
        .run();
}

#[cargo_test]
fn missing_json_output_is_not_a_successful_completion() {
    let p = project().file("src/lib.rs", "pub fn foo() {} ").build();
    let mut controller = Controller::new();
    let build = controller.spawn(
        compatibility_cargo(
            &p,
            "rustdoc --lib -- -Zunstable-options --output-format=json",
        )
        .env("RUSTC_BOOTSTRAP", "1")
        .build_command(),
    );
    let written = controller.until(build.pid, "WorkFinished", "foo", "compile");
    fs::remove_file(p.root().join("target/doc/foo.json")).unwrap();
    written.resume(0);
    let exit = build.wait(&mut controller);
    assert!(!exit.status.success(), "{exit:?}");
    assert!(
        exit.stderr.contains("unit changed while finalizing"),
        "{exit:?}"
    );
    assert!(
        !controller
            .history
            .iter()
            .any(|e| e["phase"] == "SharedValidated")
    );
}

#[cargo_test]
fn legacy_probe_enumerates_files_added_after_planning() {
    let p = project()
        .file("src/lib.rs", "pub fn foo() {}")
        .file("build.rs", "fn main() {} ")
        .build();
    let mut controller = Controller::new();
    let build = controller.spawn(native_command(&p, "target-one"));
    let written = controller.until(build.pid, "WorkFinished", "foo", "run-build-script");
    // Establish a file timestamp relation, not an elapsed-time requirement.
    // A planning-time file list would miss this new input and falsely validate.
    let newest = ["Cargo.toml", "Cargo.lock", "src/lib.rs", "build.rs"]
        .iter()
        .map(|path| {
            filetime::FileTime::from_last_modification_time(
                &fs::metadata(p.root().join(path)).unwrap(),
            )
            .unix_seconds()
        })
        .max()
        .unwrap();
    p.change_file("src/new-input", "added after the probe was prepared");
    filetime::set_file_mtime(
        p.root().join("src/new-input"),
        filetime::FileTime::from_unix_time(newest + 1, 0),
    )
    .unwrap();
    written.resume(0);
    let exit = build.wait(&mut controller);
    assert!(!exit.status.success(), "{exit:?}");
    assert!(
        exit.stderr.contains("unit changed while finalizing"),
        "{exit:?}"
    );
    assert!(
        !controller
            .history
            .iter()
            .any(|e| e["phase"] == "SharedValidated" && e["mode"] == "run-build-script")
    );
}
// Cargo starts a dependent as soon as the dependency's metadata is ready, so
// the dependent may be fully built, and verified under its gate, while the
// dependency's rlib does not exist yet. Real rustc cannot be stopped between
// the two, so the wrapper emits the metadata first and holds the code
// generation until the test opens the fifo.
const GATED_RUSTC: &str = r#"#!/usr/bin/env bash
rustc=$1; shift
gated=0
for arg in "$@"; do [[ $arg == probe ]] && gated=1; done
if [[ $gated == 0 ]]; then exec "$rustc" "$@"; fi
metadata=(); full=()
for arg in "$@"; do
  case $arg in
    --emit=*) metadata+=(--emit=dep-info,metadata); full+=("$arg");;
    --json=*) metadata+=("$arg"); full+=("${arg/,artifacts/}");;
    *) metadata+=("$arg"); full+=("$arg");;
  esac
done
"$rustc" "${metadata[@]}" || exit $?
read -r _ < "$GATE"
exec "$rustc" "${full[@]}"
"#;

#[cargo_test]
fn pipelined_dependent_is_verified_while_the_dependency_rlib_is_missing() {
    let mut controller = Controller::new();
    let p = writer_fixture(false, &paths::root().join("shared-build"));
    fs::write(
        p.root().join("Cargo.toml"),
        "[package]\nname='consumer'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nmiddle={path='middle'}\n[workspace]\n",
    )
    .unwrap();
    fs::create_dir_all(p.root().join("middle/src")).unwrap();
    fs::write(
        p.root().join("middle/Cargo.toml"),
        "[package]\nname='middle'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nprobe={path='../probe'}\n",
    )
    .unwrap();
    // Only a type crosses the edge: the metadata of the dependency, which has no
    // MIR when rustc is stopped after emitting it, is enough to build `middle`.
    fs::write(p.root().join("probe/src/lib.rs"), "pub struct Token;").unwrap();
    fs::write(
        p.root().join("middle/src/lib.rs"),
        "pub fn value() -> u32 { let _: Option<probe::Token> = None; 11 }",
    )
    .unwrap();
    fs::write(
        p.root().join("src/main.rs"),
        "fn main() { println!(\"{}\", middle::value()); }",
    )
    .unwrap();
    let wrapper = controller.dir.path().join("gated-rustc");
    let gate = controller.dir.path().join("gate");
    fs::write(&wrapper, GATED_RUSTC).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let fifo = std::ffi::CString::new(gate.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut command = p
        .cargo("build -j3 -p middle")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg("target-one")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .env("INV_MODE", "A")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("GATE", &gate)
        .build_command();
    command.env("CARGO_BUILD_GC_FREQUENCY", "never");
    let build = controller.spawn(command);
    let pid = build.pid;
    let metadata = controller.until(pid, "MetadataProduced", "probe", "compile");
    let unit_dir = metadata.lock().parent().unwrap().to_path_buf();
    metadata.resume(0);
    // The dependent finishes verification, or fails it, while the gate is shut.
    let verified = controller.until_any(
        pid,
        &["SharedValidated", "FatalConflict"],
        "middle",
        "compile",
    );
    let phase = verified.text("phase").to_owned();
    let rlib_exists = walkdir::WalkDir::new(&unit_dir)
        .into_iter()
        .map(Result::unwrap)
        .any(|e| e.path().extension().is_some_and(|ext| ext == "rlib"));
    verified.resume(0);
    // Release the code generation before any assertion so a failure here
    // cannot leave the dependency blocked.
    fs::OpenOptions::new()
        .write(true)
        .open(&gate)
        .unwrap()
        .write_all(b"go\n")
        .unwrap();
    let exit = build.wait(&mut controller);
    assert!(
        !rlib_exists,
        "the dependency rlib was written before the gate opened"
    );
    assert_eq!(phase, "SharedValidated", "{exit:?}");
    success(exit);
}

/// `cargo nextest` runs the tests of a `cargo test --no-run` that has already
/// exited, so that build hands its unit pins to a holder process, which keeps
/// them while an owner process lives. Where the test process starts Cargo
/// itself, it is the requester.
mod nextest_pins {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::utils::cargo_exe;

    const OWNER: &str = "CARGO_FORK_GC_PIN_OWNER";
    const REQUESTER: &str = "CARGO_FORK_GC_PIN_REQUESTER";

    // Off Linux only the build and its pins are looked at.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    struct Pins {
        controller: Controller,
        p: Project,
        wt: PathBuf,
        gc: PathBuf,
        home: PathBuf,
    }

    /// The test binary of one `test --no-run`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    struct Built {
        pid: u32,
        exit: Exit,
        exe: PathBuf,
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    impl Built {
        // `<build-dir>/debug/build/<pkg>/<hash>/out/<exe>`
        fn unit(&self) -> &Path {
            self.exe.parent().unwrap().parent().unwrap()
        }

        fn package(&self) -> &Path {
            self.unit().parent().unwrap()
        }

        fn pin(&self) -> PathBuf {
            self.unit().join(".cargo-gc-pin.lock")
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    impl Pins {
        fn new(early_release: bool) -> Self {
            let (p, wt, gc) = abba_fixture();
            let controller = Controller::new();
            let home = controller.dir.path().join("home");
            if early_release {
                enable_early_release(&home);
            }
            Self {
                controller,
                p,
                wt,
                gc,
                home,
            }
        }

        fn command(&self, cwd: &Path, args: &str) -> Command {
            let mut command = fork_command(&self.p, cwd, &self.home, args, "A");
            command.env("CARGO_BUILD_GC_FREQUENCY", "never");
            command
        }

        fn no_run(&self, cwd: &Path, package: &str) -> Command {
            let args = format!("test -p {package} --no-run --message-format=json -j2");
            self.command(cwd, &args)
        }

        fn build(&mut self, command: Command) -> Built {
            let build = self.controller.spawn(command);
            let pid = build.pid;
            let exit = build.wait(&mut self.controller);
            built(pid, exit)
        }

        fn collect(&mut self, package: &Path) {
            collect_everything(&mut self.controller, &self.p, &self.gc, &self.home, package);
        }
    }

    fn built(pid: u32, exit: Exit) -> Built {
        success(exit.clone());
        let exe = exit
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .unwrap_or_else(|| panic!("no test executable: {exit:?}"));
        Built { pid, exit, exe }
    }

    /// Stands in for `cargo-nextest`: prints what an outer `cargo` gave it.
    fn fake_subcommands(dir: &Path) {
        for name in ["cargo-nextest", "cargo-other"] {
            let path = dir.join(name);
            fs::write(
                &path,
                r#"#!/bin/sh
start=
if [ -r "/proc/$$/stat" ]; then
    stat=$(cat "/proc/$$/stat")
    set -- ${stat##*") "}
    start=${20}
fi
echo "self=$$:$start"
echo "owner=${CARGO_FORK_GC_PIN_OWNER-unset}"
echo "requester=${CARGO_FORK_GC_PIN_REQUESTER-unset}"
"#,
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the PATH the test itself was given"
    )]
    fn test_path() -> std::ffi::OsString {
        std::env::var_os("PATH").unwrap()
    }

    /// Runs `cargo <name>` against the fake subcommands and returns what the
    /// subcommand saw as `(self, owner, requester)`.
    fn outer_env(
        pins: &Pins,
        name: &str,
        opt_out: Option<&str>,
        hint: Option<&str>,
        requester: Option<&str>,
    ) -> (String, String, String) {
        let bin = pins.controller.dir.path().join("fake-bin");
        fs::create_dir_all(&bin).unwrap();
        fake_subcommands(&bin);
        let mut command = pins.command(&pins.p.root(), name);
        let given = test_path();
        let path = std::iter::once(bin).chain(std::env::split_paths(&given));
        command.env("PATH", std::env::join_paths(path).unwrap());
        if let Some(value) = opt_out {
            command.env("__CARGO_FORK_DEFAULTS_OPT_OUT", value);
        }
        if let Some(value) = hint {
            command.env(OWNER, value);
        }
        if let Some(value) = requester {
            command.env(REQUESTER, value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let value = |key: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("no {key} in {stdout:?}"))
                .to_owned()
        };
        (value("self="), value("owner="), value("requester="))
    }

    #[cfg(not(target_os = "linux"))]
    #[cargo_test]
    fn pins_are_not_handed_over_off_linux() {
        let mut pins = Pins::new(true);
        let mut command = pins.no_run(&pins.p.root(), "aux");
        let claimed = format!("{}:0", std::process::id());
        command.env(OWNER, &claimed).env(REQUESTER, &claimed);
        let built = pins.build(command);
        observer(&built.pin(), false);
    }

    #[cfg(not(target_os = "linux"))]
    #[cargo_test]
    fn nextest_environment_is_left_alone_off_linux() {
        let pins = Pins::new(true);
        let hint = std::process::id().to_string();
        let (_, owner, requester) = outer_env(&pins, "nextest", None, Some(&hint), None);
        assert_eq!((owner.as_str(), requester.as_str()), (&*hint, "unset"));
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::process::Child;

        /// Where the descriptor the holder must not keep is put in Cargo.
        const LEAKED_FD: i32 = 200;

        /// `<pid>:<starttime>` of a process, zombies included.
        fn identity(pid: u32) -> String {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let fields = stat.rsplit_once(')').unwrap().1;
            let start = fields.split_ascii_whitespace().nth(19).unwrap();
            format!("{pid}:{start}")
        }

        fn this_process() -> String {
            identity(std::process::id())
        }

        /// The same process id with another start time: a reused pid.
        fn stale(identity: &str) -> String {
            let (pid, start) = identity.split_once(':').unwrap();
            format!("{pid}:{}", start.parse::<u64>().unwrap() + 1)
        }

        /// Stands in for the nextest whose lifetime the pins follow.
        struct Owner(Child);

        impl Owner {
            fn new() -> Self {
                Self(
                    Command::new("cat")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .spawn()
                        .unwrap(),
                )
            }

            fn identity(&self) -> String {
                identity(self.0.id())
            }

            fn exit(mut self) {
                drop(self.0.stdin.take());
                assert!(self.0.wait().unwrap().success());
            }
        }

        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        /// Runs a wait that only a bug can leave stuck. After the time limit of
        /// the build watchdog, kills the process group `group`, holder
        /// included, and fails.
        fn watched<T>(group: u32, wait: impl FnOnce() -> T) -> T {
            let (done, cleanup) = mpsc::channel::<()>();
            let watchdog = thread::spawn(move || {
                let stuck = cleanup.recv_timeout(Duration::from_secs(180))
                    == Err(mpsc::RecvTimeoutError::Timeout);
                if stuck {
                    kill_group(group);
                }
                stuck
            });
            let value = wait();
            drop(done);
            assert!(!watchdog.join().unwrap(), "only the watchdog ended a wait");
            value
        }

        /// Waits until no open file description holds the lock.
        #[expect(
            clippy::disallowed_methods,
            reason = "observes OS locks independently of Cargo guards"
        )]
        fn released(path: &Path, group: u32) {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            watched(group, || file.lock().unwrap());
        }

        /// The same program, arguments, environment and directory as `template`,
        /// started through `program`.
        fn wrapped(template: &Command, program: impl AsRef<std::ffi::OsStr>) -> Command {
            let mut command = Command::new(program);
            for (key, value) in template.get_envs() {
                match value {
                    Some(value) => command.env(key, value),
                    None => command.env_remove(key),
                };
            }
            command.current_dir(template.get_current_dir().unwrap());
            command
        }

        fn hand_over(command: &mut Command, owner: &str) {
            command.env(OWNER, owner).env(REQUESTER, this_process());
        }

        /// Gives Cargo a descriptor without `CLOEXEC` and returns the other end
        /// of its pipe. Only that child gets it, not those of other tests.
        fn leak_into(command: &mut Command) -> (File, OwnedFd) {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            let (read, write) =
                unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let raw = write.as_raw_fd();
            // SAFETY: `dup2` is async-signal-safe; its copy has no `CLOEXEC`.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(raw, LEAKED_FD) == LEAKED_FD {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
            (read, write)
        }

        /// Builds with a leaked pipe and returns once every holder of its
        /// write end is gone.
        fn build_and_drain(pins: &mut Pins, mut command: Command) -> Built {
            let (mut read, write) = leak_into(&mut command);
            let build = pins.controller.spawn(command);
            drop(write);
            let pid = build.pid;
            let exit = build.wait(&mut pins.controller);
            let mut leaked = Vec::new();
            watched(pid, || read.read_to_end(&mut leaked).unwrap());
            built(pid, exit)
        }

        #[cargo_test]
        fn units_stay_pinned_until_the_owner_exits() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            let built = pins.build(command);
            observer(&built.pin(), true);
            // Only the pins are handed over, not the other locks of the build.
            observer(&pins.p.root().join("target/debug/.cargo-lock"), false);
            pins.collect(built.package());
            assert!(built.exe.is_file());
            observer(&built.pin(), true);
            owner.exit();
            released(&built.pin(), built.pid);
            pins.collect(built.package());
            assert!(!built.unit().exists());
        }

        #[cargo_test]
        fn a_killed_owner_releases_the_pins() {
            let mut pins = Pins::new(true);
            let mut owner = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            let built = pins.build(command);
            observer(&built.pin(), true);
            owner.0.kill().unwrap();
            released(&built.pin(), built.pid);
        }

        #[cargo_test]
        fn pins_end_with_the_build_without_a_request() {
            let mut pins = Pins::new(true);
            let command = pins.no_run(&pins.p.root(), "aux");
            let built = pins.build(command);
            observer(&built.pin(), false);
        }

        #[cargo_test]
        fn a_request_changes_nothing_without_early_release() {
            let mut pins = Pins::new(false);
            let owner = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            let built = pins.build(command);
            assert!(!built.pin().exists());
            pins.collect(built.package());
            assert!(!built.unit().exists());
        }

        #[cargo_test]
        fn a_zombie_owner_holds_nothing() {
            let mut pins = Pins::new(true);
            let mut owner = Command::new("cat").stdin(Stdio::null()).spawn().unwrap();
            // Observes the exit and leaves the process unreaped.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    owner.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &identity(owner.id()));
            let built = pins.build(command);
            released(&built.pin(), built.pid);
            owner.wait().unwrap();
        }

        #[cargo_test]
        fn an_unrelated_requester_is_not_served() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            let unrelated = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            command
                .env(OWNER, owner.identity())
                .env(REQUESTER, unrelated.identity());
            let built = pins.build(command);
            observer(&built.pin(), false);
        }

        #[cargo_test]
        fn stale_identities_are_not_served() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            for (owner, requester) in [
                (owner.identity(), stale(&this_process())),
                (stale(&owner.identity()), this_process()),
            ] {
                let mut command = pins.no_run(&pins.p.root(), "aux");
                command.env(OWNER, &owner).env(REQUESTER, &requester);
                let built = pins.build(command);
                observer(&built.pin(), false);
            }
        }

        #[cargo_test]
        fn a_nested_build_is_not_served() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            let template = pins.no_run(&pins.p.root(), "aux");
            // A shell between the requester and Cargo; `exit` keeps it from
            // replacing itself with Cargo.
            let mut command = wrapped(&template, "sh");
            command
                .args(["-c", r#""$0" "$@"; exit $?"#])
                .arg(template.get_program())
                .args(template.get_args());
            hand_over(&mut command, &owner.identity());
            let built = pins.build(command);
            observer(&built.pin(), false);
        }

        #[cargo_test]
        fn concurrent_builds_are_released_independently() {
            let mut pins = Pins::new(true);
            let owner_a = Owner::new();
            let owner_b = Owner::new();
            let mut a = pins.no_run(&pins.p.root(), "a");
            hand_over(&mut a, &owner_a.identity());
            let mut b = pins.no_run(&pins.wt, "b");
            hand_over(&mut b, &owner_b.identity());
            let a = pins.controller.spawn(a);
            let b = pins.controller.spawn(b);
            let (a_pid, b_pid) = (a.pid, b.pid);
            let a = built(a_pid, a.wait(&mut pins.controller));
            let b = built(b_pid, b.wait(&mut pins.controller));
            observer(&a.pin(), true);
            observer(&b.pin(), true);
            owner_a.exit();
            released(&a.pin(), a.pid);
            observer(&b.pin(), true);
            owner_b.exit();
            released(&b.pin(), b.pid);
        }

        #[cargo_test]
        fn an_idle_project_is_not_removed_while_its_tests_run() {
            let mut controller = Controller::new();
            let (victim, collector, home, root) = idle_project_fixture(&mut controller);
            enable_early_release(&home);
            let owner = Owner::new();
            let args = "test --lib --no-run --message-format=json";
            let mut command = fork_command(&victim, &victim.root(), &home, args, "A");
            // Leaves the project's last use as old as the fixture made it.
            command.env("CARGO_BUILD_GC_ENABLED", "false");
            hand_over(&mut command, &owner.identity());
            let build = controller.spawn(command);
            let pid = build.pid;
            let built = built(pid, build.wait(&mut controller));
            assert!(built.exe.starts_with(&root), "{:?}", built.exit);
            let project = root.join(".cargo-project-gc-lock");
            observer(&project, true);
            success(
                controller
                    .spawn(gc_command(&collector, &home))
                    .wait(&mut controller),
            );
            assert!(built.exe.is_file(), "GC removed a project in use");
            owner.exit();
            released(&project, pid);
            released(&built.pin(), pid);
            success(
                controller
                    .spawn(gc_command(&collector, &home))
                    .wait(&mut controller),
            );
            assert!(!root.exists());
        }

        #[cargo_test]
        fn the_holder_keeps_no_other_descriptor() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            let built = build_and_drain(&mut pins, command);
            // The pipe closed although the holder is still there.
            observer(&built.pin(), true);
        }

        #[cargo_test]
        fn a_holder_that_cannot_limit_its_descriptors_is_not_started() {
            let mut pins = Pins::new(true);
            let owner = Owner::new();
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            let built = pins.build(command);
            let expected = built.exit.status.code();
            owner.exit();
            released(&built.pin(), built.pid);
            for stage in ["close_range", "fcntl"] {
                let owner = Owner::new();
                let mut command = pins.no_run(&pins.p.root(), "aux");
                hand_over(&mut command, &owner.identity());
                command.env("__CARGO_TEST_PIN_HOLDER_FAIL", stage);
                let built = build_and_drain(&mut pins, command);
                assert_eq!(built.exit.status.code(), expected, "{:?}", built.exit);
                assert!(
                    built
                        .exit
                        .stderr
                        .contains("warning: failed to keep the build units protected from GC"),
                    "{stage}: {:?}",
                    built.exit
                );
                observer(&built.pin(), false);
            }
        }

        const INTERRUPTS: [libc::c_int; 4] =
            [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

        /// The holder in the process group `group`.
        fn holder_in(group: u32) -> u32 {
            let holders: Vec<u32> = fs::read_dir("/proc")
                .unwrap()
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .filter(|pid| {
                    let read = |file| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
                    let stat = String::from_utf8_lossy(&read("stat")).into_owned();
                    // `pgrp` is field 5, the third after the process name.
                    let pgrp = stat
                        .rsplit_once(')')
                        .and_then(|(_, fields)| fields.split_ascii_whitespace().nth(2));
                    pgrp == Some(&group.to_string())
                        && read("cmdline")
                            .split(|&byte| byte == 0)
                            .any(|arg| arg == b"__cargo-fork-gc-pin-holder")
                })
                .collect();
            assert_eq!(holders.len(), 1, "{holders:?}");
            holders[0]
        }

        /// Whether `signal` is discarded when sent to `pid`.
        fn ignores(pid: u32, signal: libc::c_int) -> bool {
            let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))
                .unwrap();
            u64::from_str_radix(mask.trim(), 16).unwrap() & (1 << (signal - 1)) != 0
        }

        #[cargo_test]
        fn an_interrupt_of_the_group_does_not_release_the_pins() {
            let mut pins = Pins::new(true);
            // Stands in for a nextest that handles the interrupt and goes on.
            let mut owner = Owner(
                Command::new("sh")
                    .args(["-c", "trap '' HUP INT QUIT TERM; echo ready; exec cat"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let group = owner.0.id();
            let mut ready = String::new();
            BufReader::new(owner.0.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready, "ready\n");
            let mut command = pins.no_run(&pins.p.root(), "aux");
            hand_over(&mut command, &owner.identity());
            // Cargo, and with it the holder, joins the owner's group, with the
            // default actions whatever this test process inherited.
            // SAFETY: only async-signal-safe system calls.
            unsafe {
                command.pre_exec(move || {
                    for signal in INTERRUPTS {
                        libc::signal(signal, libc::SIG_DFL);
                    }
                    match libc::setpgid(0, group as libc::pid_t) {
                        0 => Ok(()),
                        _ => Err(std::io::Error::last_os_error()),
                    }
                });
            }
            let build = pins.controller.spawn(command);
            let pid = build.pid;
            let exit = watched(group, || build.wait(&mut pins.controller));
            let built = built(pid, exit);
            // `<build-dir>/debug/build/<pkg>/<hash>/out/<exe>`
            let root = built.exe.ancestors().nth(6).unwrap();
            let locks = [built.pin(), root.join(".cargo-project-gc-lock")];
            let holder = holder_in(group);
            for signal in INTERRUPTS {
                assert_eq!(unsafe { libc::kill(-(group as libc::pid_t), signal) }, 0);
                // A holder that the signal ends could keep its locks for an
                // instant longer. An ignored signal is discarded by `kill`.
                assert!(ignores(holder, signal), "signal {signal}");
                for lock in &locks {
                    observer(lock, true);
                }
            }
            assert!(owner.0.try_wait().unwrap().is_none());
            owner.exit();
            for lock in &locks {
                released(lock, group);
            }
        }

        #[cargo_test]
        fn outer_cargo_tells_only_nextest_whom_to_follow() {
            let pins = Pins::new(true);
            let parent = std::process::id().to_string();
            let unrelated = Owner::new();
            let unrelated_pid = unrelated.0.id().to_string();
            for opt_out in [None, Some("0")] {
                for (hint, follows_parent) in [
                    (None, false),
                    (Some(parent.as_str()), true),
                    (Some(unrelated_pid.as_str()), false),
                ] {
                    let (own, owner, requester) =
                        outer_env(&pins, "nextest", opt_out, hint, Some("stale"));
                    let expected = if follows_parent {
                        this_process()
                    } else {
                        own.clone()
                    };
                    assert_eq!((owner, requester), (expected, own), "{opt_out:?} {hint:?}");
                }
            }
            let hint = Some(parent.as_str());
            let (_, owner, requester) = outer_env(&pins, "nextest", Some("1"), hint, None);
            assert_eq!((owner.as_str(), requester.as_str()), (&*parent, "unset"));
            let (_, owner, requester) = outer_env(&pins, "other", None, hint, None);
            assert_eq!((owner.as_str(), requester.as_str()), (&*parent, "unset"));
        }

        #[cargo_test]
        fn outer_cargo_leaves_the_environment_without_early_release() {
            let pins = Pins::new(false);
            let hint = std::process::id().to_string();
            let (_, owner, requester) = outer_env(&pins, "nextest", None, Some(&hint), None);
            assert_eq!((owner.as_str(), requester.as_str()), (&*hint, "unset"));
            let (_, owner, requester) = outer_env(&pins, "nextest", None, None, None);
            assert_eq!((owner.as_str(), requester.as_str()), ("unset", "unset"));
        }

        // The tests below need a real `cargo-nextest` on `PATH`.

        const SOCKET: &str = "__PIN_TEST_SOCKET";

        /// `aux` gets a test that waits for a collection and, in a second test
        /// binary, one that nextest has yet to start by then.
        fn add_nextest_tests(p: &Project) {
            p.change_file(
                "aux/src/lib.rs",
                r##"
                pub fn value() -> &'static str { "aux" }

                #[test]
                fn waits_for_the_collector() {
                    use std::io::{BufRead, Write};
                    unsafe extern "C" { fn getppid() -> i32; }
                    let path = std::env::var_os("__PIN_TEST_SOCKET").unwrap();
                    let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
                    let runner = unsafe { getppid() };
                    writeln!(socket, r#"{{"pid":{runner},"phase":"TestRunning","package":"aux","mode":"test","target":"aux","lock":""}}"#).unwrap();
                    std::io::BufReader::new(socket).read_line(&mut String::new()).unwrap();
                }
                "##,
            );
            fs::create_dir_all(p.root().join("aux/tests")).unwrap();
            fs::write(
                p.root().join("aux/tests/t.rs"),
                "#[test] fn links() { assert_eq!(aux::value(), \"aux\"); }",
            )
            .unwrap();
        }

        fn nextest_exe() -> PathBuf {
            std::env::split_paths(&test_path())
                .map(|dir| dir.join("cargo-nextest"))
                .find(|path| path.is_file())
                .expect("these tests need cargo-nextest on PATH")
        }

        /// The units of `aux` in the build-dir of `home`.
        fn aux_units(home: &Path) -> Vec<PathBuf> {
            let package = fs::read_dir(home.join("targets"))
                .unwrap()
                .map(|entry| entry.unwrap().path().join("debug/build/aux"))
                .find(|path| path.is_dir())
                .unwrap();
            fs::read_dir(package)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.is_dir())
                .collect()
        }

        fn pinned(units: &[PathBuf]) -> Vec<PathBuf> {
            let pins: Vec<_> = units
                .iter()
                .map(|unit| unit.join(".cargo-gc-pin.lock"))
                .filter(|pin| pin.is_file())
                .collect();
            assert!(!pins.is_empty(), "{units:?}");
            pins
        }

        #[cargo_test]
        #[ignore = "needs cargo-nextest; CI runs it with --ignored"]
        fn nextest_run_keeps_its_test_binaries_from_gc() {
            let mut pins = Pins::new(true);
            add_nextest_tests(&pins.p);
            let nextest = nextest_exe();
            for (early_release, through_cargo) in [(true, true), (false, true), (true, false)] {
                pins.home = pins
                    .controller
                    .dir
                    .path()
                    .join(format!("home-{early_release}-{through_cargo}"));
                if early_release {
                    enable_early_release(&pins.home);
                }
                let args = "nextest run -p aux --test-threads=1";
                let template = pins.command(&pins.p.root(), args);
                let mut command = if through_cargo {
                    pins.command(&pins.p.root(), args)
                } else {
                    let mut command = wrapped(&template, &nextest);
                    command.args(template.get_args()).env("CARGO", cargo_exe());
                    command
                };
                command.env(SOCKET, pins.controller.dir.path().join("events"));
                let run = pins.controller.spawn(command);
                let running = pins.controller.until(run.pid, "TestRunning", "aux", "test");
                let units = aux_units(&pins.home);
                let protected = early_release && through_cargo;
                if protected {
                    for pin in pinned(&units) {
                        observer(&pin, true);
                    }
                }
                pins.collect(units[0].parent().unwrap());
                let kept = units.iter().all(|unit| unit.is_dir());
                running.resume(0);
                let exit = run.wait(&mut pins.controller);
                assert_eq!(kept, protected, "{exit:?}");
                if protected {
                    success(exit.clone());
                    assert!(exit.stderr.contains("2 tests run: 2 passed"), "{exit:?}");
                } else {
                    assert!(!exit.status.success(), "{exit:?}");
                    assert!(exit.stderr.contains("failed to exec"), "{exit:?}");
                }
            }
        }

        /// A script that lists, then `exec`s the run with that metadata, and
        /// names itself as the process to follow.
        const LIST_THEN_EXEC: &str = r#"
set -e
(
    pin_owner=$BASHPID
    "$1" metadata --format-version 1 >"$2/cargo.json"
    CARGO_FORK_GC_PIN_OWNER=$pin_owner "$1" nextest list -p aux \
        --list-type binaries-only --message-format json >"$2/binaries.json"
    echo "$pin_owner"
    read -r go
    exec "$1" nextest run --cargo-metadata "$2/cargo.json" \
        --binaries-metadata "$2/binaries.json" --test-threads=1
)
exit $?
"#;

        /// Kills the script's process group if the test fails.
        struct Group(u32);

        impl Drop for Group {
            fn drop(&mut self) {
                if thread::panicking() {
                    kill_group(self.0);
                }
            }
        }

        /// Runs [`LIST_THEN_EXEC`], collects between its two steps, and kills
        /// either the outer shell or its whole process group during the run.
        fn list_then_exec(pins: &mut Pins, kill_whole_group: bool) {
            let dir = tempfile::tempdir().unwrap();
            let template = pins.command(&pins.p.root(), "nextest");
            let mut command = wrapped(&template, "bash");
            let stderr = dir.path().join("stderr");
            command
                .args(["-c", LIST_THEN_EXEC, "bash"])
                .arg(cargo_exe())
                .arg(dir.path())
                .env(SOCKET, pins.controller.dir.path().join("events"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(File::create(&stderr).unwrap())
                .process_group(0);
            let mut shell = command.spawn().unwrap();
            let group = shell.id();
            let _cleanup = Group(group);
            let mut go = shell.stdin.take().unwrap();
            let mut stdout = BufReader::new(shell.stdout.take().unwrap());
            let mut line = String::new();
            watched(group, || stdout.read_line(&mut line).unwrap());
            let runner: u32 = line
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("{}", fs::read_to_string(&stderr).unwrap()));
            assert_ne!(runner, group);
            // Reports an early failure to `until`, which would wait for ever.
            let sender = pins.controller.tx.clone();
            let log = stderr.clone();
            let shell = thread::spawn(move || {
                let status = shell.wait().unwrap();
                let exit = Exit {
                    status,
                    stdout: String::new(),
                    stderr: fs::read_to_string(log).unwrap(),
                };
                let _ = sender.send(Notice::Exit(runner, exit));
            });

            // Listed, not yet running: the build's Cargo has long exited.
            let units = aux_units(&pins.home);
            let held = pinned(&units);
            for pin in &held {
                observer(pin, true);
            }
            pins.collect(units[0].parent().unwrap());
            assert!(units.iter().all(|unit| unit.is_dir()));
            for pin in &held {
                observer(pin, true);
            }
            writeln!(go, "go").unwrap();
            // The process that was named is the one that runs the tests.
            let running = watched(group, || {
                pins.controller.until(runner, "TestRunning", "aux", "test")
            });
            if kill_whole_group {
                kill_group(group);
                shell.join().unwrap();
                for pin in &held {
                    released(pin, group);
                }
                // nextest put the test in its own group; let it finish.
                drop(running);
                pins.controller.exits.remove(&runner);
                return;
            }
            assert_eq!(unsafe { libc::kill(group as i32, libc::SIGKILL) }, 0);
            shell.join().unwrap();
            for pin in &held {
                observer(pin, true);
            }
            running.resume(0);
            for pin in &held {
                released(pin, group);
            }
            let log = fs::read_to_string(&stderr).unwrap();
            assert!(log.contains("2 tests run: 2 passed"), "{log}");
            pins.controller.exits.remove(&runner);
        }

        #[cargo_test]
        #[ignore = "needs cargo-nextest; CI runs it with --ignored"]
        fn nextest_list_then_exec_run_keeps_its_test_binaries_from_gc() {
            let mut pins = Pins::new(true);
            add_nextest_tests(&pins.p);
            list_then_exec(&mut pins, false);
            list_then_exec(&mut pins, true);
        }
    }
}
