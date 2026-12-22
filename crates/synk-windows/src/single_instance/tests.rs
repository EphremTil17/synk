use std::sync::mpsc;

use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};
use windows_sys::Win32::System::Threading::CreateEventW;

use super::*;

/// Names unique to this test run, so a real running Synk is never touched.
fn names(tag: &str) -> (String, String) {
    let pid = std::process::id();
    (
        format!("Local\\SynkTest_{tag}_{pid}_mutex"),
        format!(r"\\.\pipe\SynkTest-{tag}-{pid}"),
    )
}

fn first(launch: Launch) -> SingleInstanceGuard {
    match launch {
        Launch::First(guard) => guard,
        Launch::AlreadyRunning { .. } | Launch::LockFailed => {
            panic!("expected to be the first instance")
        }
    }
}

fn delivered(launch: &Launch) -> bool {
    match *launch {
        Launch::AlreadyRunning { delivered } => delivered,
        Launch::First(_) | Launch::LockFailed => panic!("expected another instance to be running"),
    }
}

/// A first instance serving its pipe; requests arrive on the returned channel.
fn running(tag: &str) -> (SingleInstanceGuard, String, String, mpsc::Receiver<Request>) {
    let (mutex, pipe) = names(tag);
    let guard = first(SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        None,
        Duration::ZERO,
    ));
    let (tx, rx) = mpsc::channel();
    serve(
        guard.pipe(),
        Arc::new(AtomicBool::new(false)),
        move |request| {
            let _ = tx.send(request);
        },
    )
    .unwrap();
    (guard, mutex, pipe, rx)
}

#[test]
fn a_second_launch_shows_the_first_through_the_pipe_and_does_not_start() {
    let (_first, mutex, pipe, rx) = running("show");
    let launch =
        SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&Request::Show), DELIVER_WAIT);
    assert!(delivered(&launch));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Request::Show
    );
}

#[test]
fn the_silent_autostart_launch_asks_nothing() {
    let (_first, mutex, pipe, rx) = running("silent");
    let launch = SingleInstanceGuard::acquire_named(&mutex, &pipe, None, DELIVER_WAIT);
    assert!(!delivered(&launch));
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

/// W10: Explorer's largest measured selection, 168 paths of 190 characters, arrives unchanged.
#[test]
fn a_send_of_168_long_paths_arrives_unchanged() {
    let (_first, mutex, pipe, rx) = running("send");
    let paths: Vec<PathBuf> = (0..168)
        .map(|i| {
            let head = format!(r"C:\Users\Someone\Documents\Ünïcödé ✓ folder\file {i:03} ");
            let pad = 190 - head.chars().count() - 4;
            PathBuf::from(format!("{head}{}.pdf", "x".repeat(pad)))
        })
        .collect();
    assert!(paths
        .iter()
        .all(|p| p.as_os_str().to_string_lossy().chars().count() == 190));
    let request = Request::Send(paths.clone());
    let launch = SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&request), DELIVER_WAIT);
    assert!(delivered(&launch));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Request::Send(paths)
    );
}

/// W10: the pipe's descriptor, read back from the live pipe, is owned by this user and grants this
/// user and no one else, also when Synk runs elevated (whose objects the Administrators group would
/// otherwise own). A client from another user's token cannot be run here, so this reads the
/// descriptor.
#[test]
#[expect(
    clippy::print_stdout,
    reason = "the measured descriptor goes in the report"
)]
fn the_pipe_admits_only_the_current_user() {
    let (_first, _mutex, pipe, _rx) = running("dacl");
    let client = connect(&pipe, Instant::now() + DELIVER_WAIT).unwrap();
    let mut descriptor = null_mut();
    // SAFETY: `client` is an open pipe handle; the descriptor is freed below.
    let status = unsafe {
        GetSecurityInfo(
            client,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    assert_eq!(status, 0);
    let mut text = null_mut();
    // SAFETY: `descriptor` came from `GetSecurityInfo`; `text` is freed below.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut text,
            null_mut(),
        )
    };
    assert_ne!(ok, 0);
    // SAFETY: a NUL-terminated string from the call above.
    let sddl = unsafe { from_wide_ptr(text) };
    // SAFETY: both were allocated by the calls above.
    unsafe {
        LocalFree(text.cast());
        LocalFree(descriptor);
    }
    close(client);
    println!("W10: pipe DACL {sddl}");
    let user = user_sid().unwrap();
    assert_eq!(sddl, canonical(&format!("O:{user}D:P(A;;FA;;;{user})")));
}

/// `sddl` as Windows itself writes it back, so two descriptors compare by meaning rather than by
/// spelling: a well-known account comes back as its alias (the built-in Administrator as `LA`).
fn canonical(sddl: &str) -> String {
    let wide = to_wide_null(sddl);
    let mut descriptor = null_mut();
    // SAFETY: `wide` is NUL-terminated; the descriptor is freed below.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            null_mut(),
        )
    };
    assert_ne!(ok, 0);
    let mut text = null_mut();
    // SAFETY: `descriptor` came from the call above; `text` is freed below.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut text,
            null_mut(),
        )
    };
    assert_ne!(ok, 0);
    // SAFETY: a NUL-terminated string from the call above.
    let written = unsafe { from_wide_ptr(text) };
    // SAFETY: both were allocated by the calls above.
    unsafe {
        LocalFree(text.cast());
        LocalFree(descriptor);
    }
    written
}

/// W10b: a client reaching the pipe through the network redirector (SMB loopback, so nothing
/// listens on the LAN) is refused; only clients on this machine get in.
#[test]
fn a_client_through_the_network_is_refused() {
    let (_first, _mutex, pipe, rx) = running("remote");
    let remote = pipe.replacen(r"\\.\", r"\\127.0.0.1\", 1);
    let err = connect(&remote, Instant::now()).expect_err("a remote client must be refused");
    assert_eq!(
        err.raw_os_error(),
        i32::try_from(ERROR_ACCESS_DENIED).ok(),
        "refused as remote, not unreachable (this needs the Server service for SMB loopback): {err}"
    );
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    // The same pipe, by its local name, is open to this user.
    close(connect(&pipe, Instant::now() + DELIVER_WAIT).unwrap());
}

/// W10b: a launch hands nothing to a pipe that is not owned and served by its own user. Another
/// user cannot be run here, so the running Synk (this user) is checked against a user it is not.
#[test]
fn a_pipe_of_another_user_gets_nothing() {
    let (_first, _mutex, pipe, rx) = running("owner");
    let me = user_sid().unwrap();
    let pipe_handle = connect(&pipe, Instant::now() + DELIVER_WAIT).unwrap();
    assert_eq!(pipe_users(pipe_handle).unwrap(), (me.clone(), me.clone()));
    close(pipe_handle);

    let err = deliver(&pipe, &Request::Show, DELIVER_WAIT, "S-1-5-18").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "nothing arrived"
    );
    deliver(&pipe, &Request::Show, DELIVER_WAIT, &me).unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Request::Show
    );
}

/// W10b: the running Synk takes only absolute drive and share paths from a launch.
#[test]
fn relative_and_device_paths_from_a_launch_are_dropped() {
    let (_first, mutex, pipe, rx) = running("paths");
    let kept = [
        r"C:\a b\c.txt",
        r"\\server\share\d.pdf",
        r"\\?\D:\long\e.zip",
    ];
    let dropped = [
        r"relative\f.txt",
        r"C:drive-relative.txt",
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\g.txt",
        r"\\.\pipe\other",
    ];
    let paths: Vec<PathBuf> = kept.iter().chain(&dropped).map(PathBuf::from).collect();
    let launch = SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        Some(&Request::Send(paths)),
        DELIVER_WAIT,
    );
    assert!(delivered(&launch));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Request::Send(kept.iter().map(PathBuf::from).collect())
    );
}

#[test]
fn a_malformed_request_is_ignored_and_the_pipe_keeps_serving() {
    let (_first, mutex, pipe, rx) = running("junk");
    let deadline = Instant::now() + DELIVER_WAIT;
    let client = connect(&pipe, deadline).unwrap();
    let ev = create_manual_event().unwrap();
    write_all_until(client, b"hello, not a request", ev, deadline).unwrap();
    let mut ack = [0u8];
    assert!(
        read_exact_until(client, &mut ack, ev, deadline).is_err(),
        "no acknowledgement"
    );
    close(ev);
    close(client);
    let launch =
        SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&Request::Show), DELIVER_WAIT);
    assert!(delivered(&launch));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        Request::Show
    );
}

/// VERIFY H2: a launch that reaches a Synk already exiting (Quit, then a launch within the
/// orderly shutdown) is not taken by it: the launch waits for it to go and starts Synk itself.
#[test]
fn a_launch_during_shutdown_starts_synk_once_the_exiting_one_is_gone() {
    let (mutex, pipe) = names("exiting");
    let dying = first(SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        None,
        Duration::ZERO,
    ));
    let (tx, rx) = mpsc::channel();
    serve(
        dying.pipe(),
        Arc::new(AtomicBool::new(true)),
        move |request| {
            let _ = tx.send(request);
        },
    )
    .unwrap();
    let launch = std::thread::spawn(move || {
        let launch =
            SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&Request::Show), DELIVER_WAIT);
        matches!(launch, Launch::First(_))
    });
    std::thread::sleep(Duration::from_millis(300));
    drop(dying);
    assert!(
        launch.join().unwrap(),
        "the launch must start Synk once the exiting one is gone"
    );
    assert!(rx.try_recv().is_err(), "the exiting Synk took the request");
}

/// A launch whose connection breaks because the exiting Synk ends before it answers starts Synk
/// too, once the mutex is free, instead of saying that Synk is running and did not answer.
#[test]
fn a_launch_cut_off_by_a_synk_that_just_ended_starts_synk() {
    let (mutex, pipe) = names("cut-off");
    let dying = first(SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        None,
        Duration::ZERO,
    ));
    let server = create_instance(&to_wide_null(&pipe), true, &UserOnly::new().unwrap()).unwrap();
    let launch = std::thread::spawn(move || {
        let launch =
            SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&Request::Show), DELIVER_WAIT);
        matches!(launch, Launch::First(_))
    });
    // SAFETY: `server` is a live server instance; a client that is already there counts too.
    unsafe { ConnectNamedPipe(server, null_mut()) };
    assert!(Request::decode(|buf| read_exact(server, buf)).is_some());
    // The process ends: its pipe breaks without an answer, its mutex goes a moment later.
    close(server);
    std::thread::sleep(Duration::from_millis(300));
    drop(dying);
    assert!(
        launch.join().unwrap(),
        "the launch must start Synk once the one that cut it off is gone"
    );
}

#[test]
fn a_second_server_cannot_take_the_pipe_name() {
    let (_first, _mutex, pipe, _rx) = running("squat");
    assert!(serve(&pipe, Arc::new(AtomicBool::new(false)), |_| {}).is_err());
}

#[test]
fn a_mutex_holder_without_a_pipe_is_not_counted_as_answering() {
    let (mutex, pipe) = names("old");
    // What an older Synk does: it holds the mutex and serves no pipe.
    // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
    let old_mutex = unsafe { CreateMutexW(null(), 0, to_wide_null(&mutex).as_ptr()) };
    assert!(!old_mutex.is_null());

    let launch = SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        Some(&Request::Show),
        Duration::from_millis(300),
    );
    assert!(
        !delivered(&launch),
        "the launch must tell the user instead of exiting silently"
    );
    close(old_mutex);
}

#[test]
fn a_name_taken_by_another_kind_of_object_is_a_lock_failure_not_a_running_instance() {
    let (mutex, pipe) = names("clash");
    // SAFETY: the name is a NUL-terminated UTF-16 string that outlives the call; the attributes are null.
    let squatter = unsafe { CreateEventW(null(), 0, 0, to_wide_null(&mutex).as_ptr()) };
    assert!(!squatter.is_null());

    assert!(matches!(
        SingleInstanceGuard::acquire_named(&mutex, &pipe, Some(&Request::Show), Duration::ZERO),
        Launch::LockFailed
    ));
    close(squatter);
}

#[test]
fn the_mutex_is_released_when_the_guard_drops() {
    let (mutex, pipe) = names("drop");
    drop(first(SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        None,
        Duration::ZERO,
    )));
    let _again = first(SingleInstanceGuard::acquire_named(
        &mutex,
        &pipe,
        None,
        Duration::ZERO,
    ));
}

#[test]
fn requests_survive_encoding_and_junk_is_refused() {
    for request in [
        Request::Show,
        Request::Quit,
        Request::Send(Vec::new()),
        Request::Send(vec![
            PathBuf::from(r"C:\a b\c.txt"),
            PathBuf::from(r"\\?\D:\x"),
        ]),
    ] {
        let bytes = request.encode();
        let mut at = 0;
        let decoded = Request::decode(|buf| {
            let end = at + buf.len();
            buf.copy_from_slice(bytes.get(at..end).ok_or(io::ErrorKind::UnexpectedEof)?);
            at = end;
            Ok(())
        });
        assert_eq!(decoded, Some(request));
    }
    let huge = [
        MAGIC.as_slice(),
        &[KIND_SEND],
        &1u32.to_le_bytes(),
        &u32::MAX.to_le_bytes(),
    ]
    .concat();
    let mut at = 0;
    let decoded = Request::decode(|buf| {
        let end = at + buf.len();
        buf.copy_from_slice(huge.get(at..end).ok_or(io::ErrorKind::UnexpectedEof)?);
        at = end;
        Ok(())
    });
    assert_eq!(
        decoded, None,
        "a length over the limit is refused before reading"
    );
}

#[test]
fn short_names_are_made_long_and_missing_paths_are_kept() {
    let missing = PathBuf::from(r"C:\definitely\not\here.txt");
    assert_eq!(long_path(&missing), missing);
    let here = std::env::temp_dir();
    assert!(long_path(&here).exists());
}

#[test]
fn quit_request_reaches_running_instance_and_exits_at_once_when_none_runs() {
    // AC-13 / UPD-2: with a running instance, --quit delivers Request::Quit over the pipe so the
    // instance exits its loop; with no instance running, it returns NotRunning immediately.
    let (_first, mutex, pipe, rx) = running("quit");
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        while let Ok(req) = rx.recv_timeout(Duration::from_secs(2)) {
            if req == Request::Quit {
                let _ = done_tx.send(true);
                return;
            }
        }
        let _ = done_tx.send(false);
    });
    let outcome = request_quit_named(&mutex, &pipe, DELIVER_WAIT);
    assert_eq!(outcome, QuitOutcome::Delivered);
    assert!(
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "instance loop must exit upon receiving Request::Quit"
    );
    worker.join().unwrap();

    // No instance running: must return NotRunning at once (without sleeping for the wait window).
    let (idle_mutex, idle_pipe) = names("quit_idle");
    let started = Instant::now();
    let idle = request_quit_named(&idle_mutex, &idle_pipe, Duration::from_secs(5));
    assert_eq!(idle, QuitOutcome::NotRunning);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "idle --quit must exit at once, took {:?}",
        started.elapsed()
    );

    // A mutex holder with no listening pipe returns NoAnswer within the bounded wait.
    // (0.4.0 serves the SYNK1 pipe and drops unknown kinds without answering; the next test
    // covers a live pipe that does not answer.)
    let (old_mutex_name, old_pipe) = names("quit_old");
    // SAFETY: NUL-terminated UTF-16 string; null attributes.
    let old_mutex = unsafe { CreateMutexW(null(), 0, to_wide_null(&old_mutex_name).as_ptr()) };
    assert!(!old_mutex.is_null());
    let old = request_quit_named(&old_mutex_name, &old_pipe, Duration::from_millis(150));
    assert_eq!(old, QuitOutcome::NoAnswer);
    close(old_mutex);
}

#[test]
fn quit_request_enforces_same_user_and_local_pipe_acl() {
    // AC-14 / UPD-2: a second user or remote client cannot send Request::Quit over the pipe.
    let (_first, _mutex, pipe, rx) = running("quit_acl");

    // 1. Remote client via SMB loopback is refused with ERROR_ACCESS_DENIED.
    let remote = pipe.replacen(r"\\.\", r"\\127.0.0.1\", 1);
    let err = connect(&remote, Instant::now()).expect_err("remote quit client must be refused");
    assert_eq!(
        err.raw_os_error(),
        i32::try_from(ERROR_ACCESS_DENIED).ok(),
        "remote client refused: {err}"
    );

    // 2. Client-side owner check refuses to send Request::Quit when the pipe owner/server SID
    // does not match the caller (server-side ACL refusal for another user cannot be executed
    // without a second account; the live DACL is checked in `the_pipe_admits_only_the_current_user`).
    let err = deliver(&pipe, &Request::Quit, DELIVER_WAIT, "S-1-5-18").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    // 3. Unknown kind byte on the pipe is ignored and never triggers Quit.
    let deadline = Instant::now() + DELIVER_WAIT;
    let client = connect(&pipe, deadline).unwrap();
    let ev = create_manual_event().unwrap();
    let mut bad = MAGIC.to_vec();
    bad.push(99);
    write_all_until(client, &bad, ev, deadline).unwrap();
    let mut ack = [0u8];
    assert!(read_exact_until(client, &mut ack, ev, deadline).is_err());
    close(ev);
    close(client);

    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "no unauthorized quit request may arrive"
    );
}

#[test]
fn quit_returns_no_answer_within_bound_when_server_accepts_and_never_answers() {
    // AC-27 (LOW-2): a pipe server that accepts the connection (e.g. a suspended Synk or a hung
    // handler) and never sends an ack must NOT block --quit past its stated deadline.
    // Run under a bounded wait so a regression fails cleanly instead of hanging.
    let (mutex_name, pipe_name) = names("quit_silent_server");
    // SAFETY: NUL-terminated UTF-16 string; null attributes.
    let mutex_handle = unsafe { CreateMutexW(null(), 0, to_wide_null(&mutex_name).as_ptr()) };
    assert!(!mutex_handle.is_null());

    let wide_pipe = to_wide_null(&pipe_name);
    let security = UserOnly::new().unwrap();
    let server_pipe = create_instance(&wide_pipe, true, &security).unwrap() as usize;

    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let pipe = server_pipe as HANDLE;
        // SAFETY: `pipe` is a valid server instance owned by this thread.
        let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0
            || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
        assert!(connected, "positive control: client must actually connect");
        // Read the 6-byte request so the client reaches the ack-read phase, then never answer.
        let mut req = [0u8; 6];
        let _ = read_exact(pipe, &mut req);
        let _ = accepted_tx.send(req);
        // Hold the pipe open without answering until the test tells us to clean up.
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        // SAFETY: `pipe` is our server handle; disconnect and close cleanly.
        unsafe { DisconnectNamedPipe(pipe) };
        close(pipe);
    });

    let (done_tx, done_rx) = mpsc::channel();
    let started = Instant::now();
    let client = std::thread::spawn(move || {
        let outcome = request_quit_named(&mutex_name, &pipe_name, Duration::from_millis(300));
        let _ = done_tx.send((outcome, started.elapsed()));
    });

    // Positive control: prove the client actually connected and sent the Quit frame.
    let received = accepted_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("server must accept the client and receive the 6-byte quit frame");
    assert_eq!(&received[..5], MAGIC);
    assert_eq!(received[5], KIND_QUIT);

    let result = done_rx.recv_timeout(Duration::from_millis(1500));
    let _ = release_tx.send(());
    let _ = server.join();
    let _ = client.join();
    close(mutex_handle);

    let (outcome, elapsed) =
        result.expect("request_quit_named hung instead of returning within its bounded wait");
    assert_eq!(outcome, QuitOutcome::NoAnswer);
    assert!(
        elapsed < Duration::from_millis(1500),
        "expected bounded return well under 1.5s, took {elapsed:?}"
    );
}

#[test]
fn find_user_processes_named_finds_current_process_and_excludes_self() {
    // AC-35 (LIFECYCLE-2): enumerating current-user processes by image name returns full paths
    // (positive control: finds this test process when exclude_pid = 0) and skips excluded PID.
    let current = std::env::current_exe().unwrap();
    let name = current.file_name().unwrap().to_str().unwrap();

    let with_self = find_user_processes_named(name, 0);
    assert!(
        with_self
            .iter()
            .any(|p| p.as_os_str().eq_ignore_ascii_case(current.as_os_str())),
        "expected current exe {} in {with_self:?}",
        current.display()
    );

    let without_self = find_user_processes_named(name, std::process::id());
    assert!(
        !without_self
            .iter()
            .any(|p| p.as_os_str().eq_ignore_ascii_case(current.as_os_str())),
        "excluded self PID must not appear in {without_self:?}"
    );
}
