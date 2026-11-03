// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use sha2::{Digest, Sha256};

use crate::common::{TestHome, TestProcess};

fn namespace(socket: &Path) -> PathBuf {
    let identity = fs::canonicalize(socket.parent().unwrap())
        .unwrap()
        .join(socket.file_name().unwrap());
    let hash = hex::encode(Sha256::digest(identity.as_os_str().as_encoded_bytes()));
    let uid = nix::unistd::geteuid().as_raw();
    PathBuf::from(format!("/tmp/rumpel-{uid}")).join(&hash[..32])
}

fn spawn(home: &TestHome, socket: &Path) -> TestProcess {
    TestProcess::spawn(
        Command::new("rumpel")
            .arg("daemon")
            .env("HOME", home.path())
            .env("PATH", home.bin_dir())
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("RUMPELPOD_DAEMON_SOCKET", socket),
    )
}

fn wait_for_listener(process: &mut TestProcess, socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(socket) {
            Ok(mut stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_millis(200)))
                    .unwrap();
                stream
                    .write_all(
                        b"GET /ready-test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                let mut response = String::new();
                match BufReader::new(stream).read_line(&mut response) {
                    Ok(_) if response.starts_with("HTTP/1.1 404") => return,
                    Ok(_) => panic!("unexpected daemon response: {response:?}"),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => panic!("reading daemon readiness response: {error}"),
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => panic!("connecting to daemon: {error}"),
        }
        assert!(
            process.child.try_wait().unwrap().is_none(),
            "daemon exited: {}",
            process.output()
        );
        assert!(
            Instant::now() < deadline,
            "daemon did not listen: {}",
            process.output()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stop(process: &mut TestProcess, signal: Signal) {
    kill(Pid::from_raw(process.child.id() as i32), signal).expect("signal daemon");
    process.failure(Duration::from_secs(5), "daemon must terminate on signal");
    assert_eq!(
        process.child.try_wait().unwrap().unwrap().signal(),
        Some(signal as i32)
    );
}

#[test]
fn daemon_sockets_isolate_coexisting_daemons_and_lock_endpoint() {
    let runtime = tempfile::Builder::new()
        .prefix("rp-sockets-")
        .tempdir_in("/tmp")
        .unwrap();
    let first_socket = runtime.path().join("first.sock");
    let second_socket = runtime.path().join("second.sock");
    let first_home = TestHome::new();
    let second_home = TestHome::new();
    let mut first = spawn(&first_home, &first_socket);
    let mut second = spawn(&second_home, &second_socket);
    wait_for_listener(&mut first, &first_socket);
    wait_for_listener(&mut second, &second_socket);
    let first_namespace = namespace(&first_socket);
    let second_namespace = namespace(&second_socket);
    assert_ne!(first_namespace, second_namespace);
    let first_proxy = first_namespace.join("sockets/first.sock");
    let second_proxy = second_namespace.join("sockets/second.sock");
    let _first_listener = UnixListener::bind(&first_proxy).unwrap();
    let _second_listener = UnixListener::bind(&second_proxy).unwrap();
    let original_control = fs::metadata(&first_socket).unwrap().ino();
    let original_lock = fs::metadata(first_namespace.join("owner.lock"))
        .unwrap()
        .ino();

    // A duplicate must fail before touching either live namespace or the
    // control listener. Parent-directory aliases must map to the same lock.
    let alias = runtime.path().join("alias");
    symlink(runtime.path(), &alias).unwrap();
    let mut duplicate = spawn(&first_home, &alias.join("first.sock"));
    let output = duplicate.failure(
        Duration::from_secs(5),
        "duplicate daemon must reject the live owner",
    );
    assert!(
        output.contains("already owned by another daemon"),
        "{output}"
    );
    assert_eq!(fs::metadata(&first_socket).unwrap().ino(), original_control);
    assert_eq!(
        fs::metadata(first_namespace.join("owner.lock"))
            .unwrap()
            .ino(),
        original_lock
    );
    assert!(first_proxy.try_exists().unwrap());
    assert!(second_proxy.try_exists().unwrap());

    let _open_client = UnixStream::connect(&first_socket).unwrap();
    stop(&mut first, Signal::SIGTERM);
    assert!(first_proxy.try_exists().unwrap());
    let mut restarted = spawn(&first_home, &first_socket);
    wait_for_listener(&mut restarted, &first_socket);
    assert!(!first_proxy.try_exists().unwrap());
    assert!(second_proxy.try_exists().unwrap());
    assert!(UnixStream::connect(&second_socket).is_ok());
    stop(&mut restarted, Signal::SIGTERM);
    stop(&mut second, Signal::SIGINT);
    assert!(second_proxy.try_exists().unwrap());
    assert!(first_namespace.join("owner.lock").try_exists().unwrap());
    fs::remove_dir_all(first_namespace).unwrap();
    fs::remove_dir_all(second_namespace).unwrap();
}

#[test]
fn daemon_sockets_restart_reclaims_crash_leftovers() {
    let runtime = tempfile::Builder::new()
        .prefix("rp-sockets-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = runtime.path().join("daemon.sock");
    let home = TestHome::new();
    let mut daemon = spawn(&home, &socket);
    wait_for_listener(&mut daemon, &socket);
    let directory = namespace(&socket);
    let stale = directory.join("sockets/stale.sock");
    let stale_listener = UnixListener::bind(&stale).unwrap();
    drop(stale_listener);
    let lock_inode = fs::metadata(directory.join("owner.lock")).unwrap().ino();
    daemon.abandon();
    assert!(stale.try_exists().unwrap(), "SIGKILL cannot run cleanup");

    let mut restarted = spawn(&home, &socket);
    // The old control socket exists after SIGKILL; wait for a successful
    // connection, rather than mistaking its existence for readiness.
    wait_for_listener(&mut restarted, &socket);
    assert!(!stale.try_exists().unwrap());
    assert_eq!(
        fs::metadata(directory.join("owner.lock")).unwrap().ino(),
        lock_inode
    );
    let sockets = directory.join("sockets");
    assert_eq!(
        fs::metadata(&sockets).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let _new_listener = UnixListener::bind(sockets.join("new.sock")).unwrap();
    stop(&mut restarted, Signal::SIGTERM);
    assert!(sockets.join("new.sock").try_exists().unwrap());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn daemon_sockets_reject_symlinked_ownership_lock() {
    let runtime = tempfile::Builder::new()
        .prefix("rp-sockets-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = runtime.path().join("daemon.sock");
    let home = TestHome::new();
    let mut daemon = spawn(&home, &socket);
    wait_for_listener(&mut daemon, &socket);
    let directory = namespace(&socket);
    stop(&mut daemon, Signal::SIGTERM);
    let lock = directory.join("owner.lock");
    fs::remove_file(&lock).unwrap();
    let unrelated = runtime.path().join("unrelated");
    fs::write(&unrelated, "keep this file").unwrap();
    symlink(&unrelated, lock).unwrap();
    let mut rejected = spawn(&home, &socket);
    let output = rejected.failure(
        Duration::from_secs(5),
        "symlinked ownership lock must be rejected",
    );
    assert!(
        output.contains("opening daemon socket ownership lock"),
        "{output}"
    );
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep this file");
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn daemon_sockets_socket_activation_uses_inherited_identity() {
    let runtime = tempfile::Builder::new()
        .prefix("rp-sockets-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = runtime.path().join("activated.sock");
    let configured_socket = runtime.path().join("unused.sock");
    let home = TestHome::new();
    let listener = UnixListener::bind(&socket).unwrap();
    let control_inode = fs::metadata(&socket).unwrap().ino();
    let fd = listener.as_raw_fd();
    let mut command = Command::new("sh");
    command
        .args(["-c", "LISTEN_PID=$$; export LISTEN_PID; exec rumpel daemon"])
        .env("HOME", home.path())
        .env("PATH", home.bin_dir())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("RUMPELPOD_DAEMON_SOCKET", &configured_socket)
        .env("LISTEN_FDS", "1");
    // Socket activation passes the listening descriptor at fd 3 across exec.
    // Only async-signal-safe descriptor operations run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut daemon = TestProcess::spawn(&mut command);
    wait_for_listener(&mut daemon, &socket);
    let directory = namespace(&socket);
    assert!(directory.join("sockets").is_dir());
    assert!(!namespace(&configured_socket).try_exists().unwrap());
    let _proxy = UnixListener::bind(directory.join("sockets/proxy.sock")).unwrap();
    let mut duplicate = spawn(&home, &socket);
    let output = duplicate.failure(
        Duration::from_secs(5),
        "activated listener must own its namespace",
    );
    assert!(
        output.contains("already owned by another daemon"),
        "{output}"
    );
    stop(&mut daemon, Signal::SIGTERM);
    assert!(directory.join("sockets/proxy.sock").try_exists().unwrap());
    let mut restarted = TestProcess::spawn(&mut command);
    wait_for_listener(&mut restarted, &socket);
    assert!(!directory.join("sockets/proxy.sock").try_exists().unwrap());
    assert_eq!(fs::metadata(&socket).unwrap().ino(), control_inode);
    stop(&mut restarted, Signal::SIGTERM);
    fs::remove_dir_all(directory).unwrap();
}
