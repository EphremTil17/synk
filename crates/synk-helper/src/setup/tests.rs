use super::*;

const ANNA: &str = "S-1-5-21-1-2-3-1001";
const BEN: &str = "S-1-5-21-1-2-3-1002";

#[derive(Debug, Clone, PartialEq, Eq)]
struct FakeService {
    /// The revision whose install wrote its settings.
    settings: u32,
    enabled: bool,
    running: bool,
    users: Vec<String>,
}

/// Everything an install leaves on a PC. Exes are known by their revision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Pc {
    folder: bool,
    exe: Option<u32>,
    aside: Option<u32>,
    service: Option<FakeService>,
    state: Option<State>,
    event_source: bool,
    apps_entry: bool,
}

impl Pc {
    fn installed(revision: u32, users: &[&str]) -> Self {
        let users: Vec<String> = users.iter().map(|&user| user.into()).collect();
        Self {
            folder: true,
            exe: Some(revision),
            aside: None,
            service: Some(FakeService {
                settings: revision,
                enabled: true,
                running: false,
                users: users.clone(),
            }),
            state: Some(State { revision, users }),
            event_source: true,
            apps_entry: true,
        }
    }

    fn running(mut self) -> Self {
        self.service.as_mut().unwrap().running = true;
        self
    }
}

/// Whether another program holds the service open, which keeps a deleted one there, marked.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Held {
    #[default]
    No,
    Yes,
    /// It lets go while the helper waits.
    UntilWaitedFor,
}

#[derive(Default)]
struct Fake {
    pc: Pc,
    /// The step that fails, counted from 0.
    fails: Option<usize>,
    /// The steps taken so far.
    steps: Vec<&'static str>,
    /// The service is marked for deletion.
    marked: bool,
    held: Held,
    /// The exe can be neither deleted nor moved.
    exe_stuck: bool,
}

impl Fake {
    fn new(pc: Pc) -> Self {
        Self {
            pc,
            ..Self::default()
        }
    }

    fn step(&mut self, name: &'static str) -> io::Result<()> {
        let at = self.steps.len();
        self.steps.push(name);
        if self.fails == Some(at) {
            return Err(win32_error(1000 + u32::try_from(at).unwrap()));
        }
        Ok(())
    }

    fn marked(&self) -> io::Result<()> {
        if self.marked {
            return Err(win32_error(ERROR_SERVICE_MARKED_FOR_DELETE));
        }
        Ok(())
    }

    fn service_mut(&mut self) -> io::Result<&mut FakeService> {
        self.marked()?;
        self.pc.service.as_mut().ok_or_else(|| win32_error(1060))
    }
}

impl Machine for Fake {
    fn user(&mut self, sid: &str) -> io::Result<String> {
        self.step("user")?;
        Ok(sid.into())
    }

    fn state(&mut self) -> io::Result<Option<State>> {
        self.step("state")?;
        Ok(self.pc.state.clone())
    }

    fn write_state(&mut self, state: &State) -> io::Result<()> {
        self.step("write state")?;
        self.pc.state = Some(state.clone());
        Ok(())
    }

    fn delete_state(&mut self) -> io::Result<()> {
        self.step("delete state")?;
        self.pc.state = None;
        Ok(())
    }

    fn disable_service(&mut self) -> io::Result<bool> {
        self.step("disable")?;
        self.marked()?;
        Ok(self
            .pc
            .service
            .as_mut()
            .map(|service| service.enabled = false)
            .is_some())
    }

    fn stop_service(&mut self) -> io::Result<()> {
        self.step("stop")?;
        if let Some(service) = &mut self.pc.service {
            service.running = false;
        }
        Ok(())
    }

    fn put_service(&mut self) -> io::Result<()> {
        self.step("put service")?;
        self.marked()?;
        let service = self.pc.service.get_or_insert(FakeService {
            settings: REVISION,
            enabled: false,
            running: false,
            users: Vec::new(),
        });
        service.settings = REVISION;
        service.enabled = false;
        Ok(())
    }

    fn admit_users(&mut self, users: &[String]) -> io::Result<()> {
        self.step("admit users")?;
        self.service_mut()?.users = users.to_vec();
        Ok(())
    }

    fn admit_user(&mut self, user: &str) -> io::Result<bool> {
        self.step("admit user")?;
        self.marked()?;
        let Some(service) = &mut self.pc.service else {
            return Ok(false);
        };
        if !service.users.iter().any(|known| known == user) {
            service.users.push(user.into());
        }
        Ok(true)
    }

    fn enable_service(&mut self) -> io::Result<()> {
        self.step("enable")?;
        self.service_mut()?.enabled = true;
        Ok(())
    }

    fn delete_service(&mut self) -> io::Result<()> {
        self.step("delete service")?;
        if self.held == Held::Yes && self.pc.service.is_some() {
            self.marked = true;
        } else {
            self.pc.service = None;
        }
        Ok(())
    }

    fn service_gone(&mut self, wait: Duration) -> bool {
        assert!(wait <= Duration::from_secs(10));
        if self.marked && self.held == Held::UntilWaitedFor {
            self.marked = false;
            self.pc.service = None;
        }
        self.pc.service.is_none()
    }

    fn make_folder(&mut self) -> io::Result<()> {
        self.step("make folder")?;
        self.pc.folder = true;
        Ok(())
    }

    fn has_exe(&mut self) -> bool {
        self.pc.exe.is_some()
    }

    fn set_exe_aside(&mut self) -> io::Result<()> {
        self.step("set exe aside")?;
        self.startable_exe_must_stay();
        self.pc.aside = self.pc.exe.take();
        Ok(())
    }

    fn write_exe(&mut self) -> io::Result<()> {
        self.step("write exe")?;
        self.startable_exe_must_stay();
        assert_eq!(self.pc.exe, None, "a new file, never over another");
        self.pc.exe = Some(REVISION);
        Ok(())
    }

    fn restore_exe(&mut self) -> io::Result<()> {
        self.step("restore exe")?;
        self.startable_exe_must_stay();
        if let Some(old) = self.pc.aside.take() {
            self.pc.exe = Some(old);
        }
        Ok(())
    }

    fn drop_old_exe(&mut self) -> io::Result<()> {
        self.step("drop old exe")?;
        self.pc.aside = None;
        Ok(())
    }

    fn remove_exe(&mut self) -> io::Result<()> {
        self.step("remove exe")?;
        if self.exe_stuck {
            return Err(win32_error(32));
        }
        self.pc.exe = None;
        Ok(())
    }

    fn remove_folder(&mut self) -> io::Result<()> {
        self.step("remove folder")?;
        self.pc.aside = None;
        if self.pc.exe.is_some() {
            return Err(win32_error(145));
        }
        self.pc.folder = false;
        Ok(())
    }

    fn add_event_source(&mut self) -> io::Result<()> {
        self.step("add event source")?;
        self.pc.event_source = true;
        Ok(())
    }

    fn remove_event_source(&mut self) -> io::Result<()> {
        self.step("remove event source")?;
        self.pc.event_source = false;
        Ok(())
    }

    fn add_apps_entry(&mut self) -> io::Result<()> {
        self.step("add apps entry")?;
        self.pc.apps_entry = true;
        Ok(())
    }

    fn remove_apps_entry(&mut self) -> io::Result<()> {
        self.step("remove apps entry")?;
        self.pc.apps_entry = false;
        Ok(())
    }
}

impl Fake {
    /// The exe never changes while someone could start the service with it.
    fn startable_exe_must_stay(&self) {
        let startable = |service: &FakeService| service.enabled || service.running;
        assert!(!self.pc.service.as_ref().is_some_and(startable));
    }
}

#[test]
fn an_install_is_complete_and_can_be_repeated() {
    let mut machine = Fake::default();
    install_on(&mut machine, ANNA).unwrap();
    let expected = Pc::installed(REVISION, &[ANNA]);
    assert_eq!(machine.pc, expected);
    machine.pc = machine.pc.running();
    install_on(&mut machine, ANNA).unwrap();
    assert_eq!(machine.pc, expected);
    install_on(&mut machine, BEN).unwrap();
    assert_eq!(machine.pc, Pc::installed(REVISION, &[ANNA, BEN]));
}

#[test]
fn an_older_helper_is_replaced() {
    let mut machine = Fake::new(Pc::installed(REVISION - 1, &[ANNA]).running());
    install_on(&mut machine, ANNA).unwrap();
    assert_eq!(machine.pc, Pc::installed(REVISION, &[ANNA]));
}

/// Run an install on `before` with each of its steps failing in turn, and check what it leaves.
fn every_failure_leaves(before: &Pc, expected: &Pc) {
    let mut complete = Fake::new(before.clone());
    install_on(&mut complete, BEN).unwrap();
    // The last step only tidies up after an install that is already through.
    assert_eq!(complete.steps.last(), Some(&"drop old exe"));
    let count = complete.steps.len() - 1;
    for (at, &step) in complete.steps[..count].iter().enumerate() {
        let mut machine = Fake::new(before.clone());
        machine.fails = Some(at);
        let code = install_on(&mut machine, BEN).unwrap_err().raw_os_error();
        if let (Some(after), Some(before)) = (&mut machine.pc.service, &before.service) {
            // The old exe gets this version's settings: nobody kept its own.
            after.settings = before.settings;
        }
        let expected_code = i32::try_from(1000 + at).unwrap();
        assert_eq!(code, Some(expected_code), "the first error of {step}");
        let untouched = ["user", "state", "disable"].contains(&step);
        let expected = if untouched { before } else { expected };
        assert_eq!(&machine.pc, expected, "{step} failed");
    }
}

#[test]
fn a_failed_fresh_install_leaves_nothing() {
    every_failure_leaves(&Pc::default(), &Pc::default());
}

#[test]
fn a_failed_update_leaves_the_old_helper_working() {
    let before = Pc::installed(REVISION - 1, &[ANNA]);
    every_failure_leaves(&before, &before);
}

/// Nothing of a newer Synk's helper is this one's to change: not its exe, not its service's
/// settings, and not whether it can be started.
#[test]
fn a_newer_helper_only_gets_the_user() {
    let newer = Pc::installed(REVISION + 1, &[ANNA]).running();
    let mut machine = Fake::new(newer.clone());
    install_on(&mut machine, BEN).unwrap();
    let steps = ["user", "state", "admit user", "write state", "stop"];
    assert_eq!(machine.steps, steps);
    assert_eq!(machine.pc, Pc::installed(REVISION + 1, &[ANNA, BEN]));

    for (at, step) in steps.into_iter().enumerate() {
        let mut machine = Fake::new(newer.clone());
        machine.fails = Some(at);
        let code = install_on(&mut machine, BEN).unwrap_err().raw_os_error();
        assert_eq!(code, Some(i32::try_from(1000 + at).unwrap()), "{step}");
        // What may stay is the right to start the service.
        machine.pc.service.as_mut().unwrap().users = vec![ANNA.into()];
        assert_eq!(machine.pc, newer, "{step} failed");
    }
}

/// Without its exe or its service a newer helper is broken, and this version's replaces it whole:
/// a mix of the two would be neither.
#[test]
fn a_newer_helper_that_is_not_complete_is_replaced() {
    let broken: [fn(&mut Fake); 3] = [
        |machine| machine.pc.exe = None,
        |machine| machine.pc.service = None,
        |machine| (machine.marked, machine.held) = (true, Held::UntilWaitedFor),
    ];
    for break_it in broken {
        let mut machine = Fake::new(Pc::installed(REVISION + 1, &[ANNA]));
        break_it(&mut machine);
        install_on(&mut machine, BEN).unwrap();
        assert_eq!(machine.pc, Pc::installed(REVISION, &[ANNA, BEN]));
    }
}

#[test]
fn a_failed_repair_of_a_broken_helper_leaves_nothing() {
    let mut without_exe = Pc::installed(REVISION - 1, &[ANNA]);
    without_exe.exe = None;
    let mut without_service = Pc::installed(REVISION - 1, &[ANNA]);
    without_service.service = None;
    for before in [without_exe, without_service] {
        every_failure_leaves(&before, &Pc::default());
    }
}

#[test]
fn a_service_marked_for_deletion_is_waited_for() {
    let marked = |held| {
        let mut machine = Fake::new(Pc {
            service: Some(FakeService {
                settings: REVISION,
                enabled: true,
                running: false,
                users: Vec::new(),
            }),
            ..Pc::default()
        });
        (machine.marked, machine.held) = (true, held);
        machine
    };
    let mut machine = marked(Held::UntilWaitedFor);
    install_on(&mut machine, ANNA).unwrap();
    assert_eq!(machine.pc, Pc::installed(REVISION, &[ANNA]));

    let mut machine = marked(Held::Yes);
    let before = machine.pc.clone();
    let err = install_on(&mut machine, ANNA).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(1072));
    assert_eq!(machine.pc, before, "nothing was written");
}

#[test]
fn an_uninstall_removes_everything_in_order() {
    let mut machine = Fake::new(Pc::installed(REVISION, &[ANNA, BEN]).running());
    uninstall_from(&mut machine).unwrap();
    assert_eq!(machine.pc, Pc::default());
    assert_eq!(
        machine.steps,
        [
            "disable",
            "stop",
            "delete service",
            "remove exe",
            "remove folder",
            "remove event source",
            "delete state",
            "remove apps entry",
        ]
    );
}

#[test]
fn an_uninstall_does_not_mind_missing_pieces() {
    let all = Pc::installed(REVISION, &[ANNA]);
    let missing: [fn(&mut Pc); 6] = [
        |pc| pc.service = None,
        |pc| pc.exe = None,
        |pc| (pc.exe, pc.folder) = (None, false),
        |pc| pc.event_source = false,
        |pc| pc.state = None,
        |pc| pc.apps_entry = false,
    ];
    for remove in missing {
        let mut pc = all.clone();
        remove(&mut pc);
        let mut machine = Fake::new(pc);
        uninstall_from(&mut machine).unwrap();
        assert_eq!(machine.pc, Pc::default());
    }
    uninstall_from(&mut Fake::default()).unwrap();
}

/// What is left must stay visible, or nobody would remove it: with the service or the exe the
/// record stays too, and a second run finishes the job.
#[test]
fn a_service_or_exe_that_will_not_go_keeps_the_record() {
    let installed = Pc::installed(REVISION, &[ANNA]);
    let mut machine = Fake::new(installed.clone().running());
    machine.held = Held::Yes;
    let err = uninstall_from(&mut machine).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(1072));
    assert_eq!(machine.pc.exe, None, "the later steps ran");
    assert!(!machine.pc.folder);
    assert_eq!(machine.pc.state, installed.state);
    assert!(machine.pc.apps_entry);
    machine.held = Held::UntilWaitedFor;
    uninstall_from(&mut machine).unwrap();
    assert_eq!(machine.pc, Pc::default());

    let mut machine = Fake::new(installed.clone());
    machine.exe_stuck = true;
    let err = uninstall_from(&mut machine).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(32), "the first error");
    assert_eq!(machine.pc.service, None);
    assert_eq!(machine.pc.state, installed.state);
    assert!(machine.pc.apps_entry);
}

#[test]
fn a_failed_uninstall_step_does_not_stop_the_later_ones() {
    let installed = Pc::installed(REVISION, &[ANNA]);
    for (at, step) in [
        (1, "stop"),
        (4, "remove folder"),
        (5, "remove event source"),
    ] {
        let mut machine = Fake::new(installed.clone());
        machine.fails = Some(at);
        let err = uninstall_from(&mut machine).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(1000 + i32::try_from(at).unwrap()));
        assert_eq!(machine.steps[at], step);
        assert_eq!(machine.pc.service, None, "{step}");
        assert_eq!(machine.pc.exe, None, "{step}");
        assert_eq!(machine.pc.state, None, "{step}");
        assert!(!machine.pc.apps_entry, "{step}");
    }
}
