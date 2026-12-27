//! Scheduler and shell access are confined to the calling COM apartment.
use crate::common::*;
use std::{path::Path, ptr::null_mut};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, VARIANT_FALSE},
        System::{Com::*, TaskScheduler::*, Variant::VARIANT},
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{BSTR, HRESULT, Interface, PCWSTR},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{Authorization::ConvertSidToStringSidW, *},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
pub const SYNC: &str = "ManagerSync";
#[cfg(test)]
mod lookup_tests;
#[cfg(test)]
mod repeat_probe;
pub const PREFIX: &str = r"\CodexResetCredit\";
#[cfg_attr(test, derive(Clone))]
pub struct Tasks(ITaskFolder);
pub struct Task {
    pub name: String,
    pub xml: String,
    pub enabled: bool,
    pub running: bool,
}
fn com<T>(v: windows::core::Result<T>) -> R<T> {
    v.map_err(|_| "SCHEDULER")
}
const FILE_NOT_FOUND: HRESULT = ERROR_FILE_NOT_FOUND.to_hresult();
const PATH_NOT_FOUND: HRESULT = ERROR_PATH_NOT_FOUND.to_hresult();

// GetTask can also return FILE_NOT_FOUND on a stale folder handle. Only the
// failure path reopens the folder, without ever creating it.
fn resolve_task(
    found: windows::core::Result<IRegisteredTask>,
    confirm_folder: impl FnOnce() -> R<()>,
) -> R<IRegisteredTask> {
    match found {
        Ok(task) => Ok(task),
        Err(e) if e.code() == FILE_NOT_FOUND => {
            confirm_folder()?;
            Err("MISSING_TASK")
        }
        Err(_) => Err("TASK"),
    }
}
fn resolve_folder(
    found: windows::core::Result<ITaskFolder>,
    create: bool,
    make: impl FnOnce() -> R<ITaskFolder>,
) -> R<ITaskFolder> {
    match found {
        Ok(folder) => Ok(folder),
        Err(e) if matches!(e.code(), FILE_NOT_FOUND | PATH_NOT_FOUND) => {
            if create {
                make()
            } else {
                Err("NOT_INSTALLED")
            }
        }
        Err(_) => Err("SCHEDULER"),
    }
}
enum Listing<'a> {
    Full,
    Inventory(Option<&'a str>),
}
impl Listing<'_> {
    fn needs_xml(&self, name: &str, state: TASK_STATE, enabled: bool) -> bool {
        match self {
            Self::Full => true,
            Self::Inventory(current) => {
                enabled || state != TASK_STATE_DISABLED || name == SYNC || *current == Some(name)
            }
        }
    }
}
fn running(state: TASK_STATE) -> bool {
    matches!(state, TASK_STATE_RUNNING | TASK_STATE_QUEUED)
}
// An unknown state cannot establish that an instance has exited.
fn named_running(state: TASK_STATE) -> R<bool> {
    check(state != TASK_STATE_UNKNOWN, "TASK")?;
    Ok(running(state))
}
#[test]
fn unknown_is_not_confirmation_that_a_named_task_stopped() {
    assert_eq!(named_running(TASK_STATE_UNKNOWN), Err("TASK"));
    for state in [TASK_STATE_RUNNING, TASK_STATE_QUEUED] {
        assert_eq!(named_running(state), Ok(true));
    }
    for state in [TASK_STATE_READY, TASK_STATE_DISABLED] {
        assert_eq!(named_running(state), Ok(false));
    }
}
thread_local! {static COM:bool=unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED).is_ok()};}
fn sid() -> R<String> {
    #[cfg(test)]
    if std::env::var_os("CODEX_RESET_TEST_MOCK_SID").is_some() {
        return Ok("S-1-5-21-1-2-3-1001".into());
    }
    unsafe {
        let mut h = null_mut();
        check(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) != 0,
            "USER",
        )?;
        let mut buf = [0usize; 128];
        let mut n = 0;
        let ok = GetTokenInformation(
            h,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as _,
            &mut n,
        );
        CloseHandle(h);
        check(ok != 0, "USER")?;
        let mut p = null_mut();
        check(
            ConvertSidToStringSidW((*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid, &mut p) != 0,
            "USER",
        )?;
        let s = PCWSTR(p).to_string().map_err(|_| "USER");
        LocalFree(p.cast());
        s
    }
}
impl Tasks {
    #[cfg(test)]
    pub fn isolated(test: impl FnOnce(&Tasks)) {
        assert!(COM.with(|v| *v));
        unsafe {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER).unwrap();
            let v = VARIANT::default();
            service.Connect(&v, &v, &v, &v).unwrap();
            let parent = service.GetFolder(&BSTR::from(r"\")).unwrap();
            let name = BSTR::from(format!("CodexResetSmoke-{}", uuid::Uuid::new_v4()));
            let tasks = Tasks(parent.CreateFolder(&name, &v).unwrap());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&tasks)));
            for t in tasks.list().unwrap() {
                tasks.delete(&t.name).unwrap()
            }
            parent.DeleteFolder(&name, 0).unwrap();
            if let Err(panic) = result {
                std::panic::resume_unwind(panic)
            }
        }
    }
    pub fn open(create: bool) -> R<Self> {
        Self::open_folder(PREFIX.trim_matches('\\'), create)
    }
    fn open_folder(name: &str, create: bool) -> R<Self> {
        check(COM.with(|c| *c), "COM")?;
        unsafe {
            let s: ITaskService =
                com(CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER))?;
            let v = VARIANT::default();
            com(s.Connect(&v, &v, &v, &v))?;
            let found = s.GetFolder(&BSTR::from(format!(r"\{name}")));
            resolve_folder(found, create, || {
                let root = com(s.GetFolder(&BSTR::from(r"\")))?;
                com(root.CreateFolder(&BSTR::from(name), &v))
            })
            .map(Self)
        }
    }
    /// Installation and backups need every definition, even when disabled.
    pub fn list(&self) -> R<Vec<Task>> {
        self.read_list(Listing::Full)
    }
    /// Enumerate every task. Only disabled history has an empty xml field.
    /// Pass the current task's leaf name, without the scheduler folder.
    pub fn inventory_list(&self, current: Option<&str>) -> R<Vec<Task>> {
        self.read_list(Listing::Inventory(current))
    }
    // The guard and the controller validate the current task and ManagerSync
    // separately. This check needs only the names of other active tasks.
    pub fn check_inventory<T: Send>(
        &self,
        current: Option<&str>,
        history: impl Fn() -> R<T> + Sync,
    ) -> R<T> {
        let items = unsafe { com(self.0.GetTasks(TASK_ENUM_HIDDEN.0))? };
        let count = unsafe { com(items.Count())? };
        let active = || unsafe {
            for i in 1..=count {
                let t = com(items.get_Item(&VARIANT::from(i)))?;
                let state = com(t.State())?;
                let enabled = com(t.Enabled())?.0 != 0;
                if enabled || running(state) {
                    let name = com(t.Name())?.to_string();
                    check(name == SYNC || current == Some(&name), "EXTRA_TASK")?;
                }
            }
            Ok(())
        };
        // No persistent worker or cached evidence. With long histories the
        // file scan can run alongside COM, which stays on this thread.
        if count < 64 {
            active()?;
            return history();
        }
        std::thread::scope(|scope| {
            let scan = std::thread::Builder::new().spawn_scoped(scope, &history);
            let result = active();
            let files = match scan {
                Ok(thread) => thread.join().map_err(|_| "READ")?,
                Err(_) => history(),
            };
            result.and(files)
        })
    }
    fn read_list(&self, listing: Listing<'_>) -> R<Vec<Task>> {
        unsafe {
            let items = com(self.0.GetTasks(TASK_ENUM_HIDDEN.0))?;
            let mut tasks = Vec::new();
            for i in 1..=com(items.Count())? {
                let t = com(items.get_Item(&VARIANT::from(i)))?;
                let st = com(t.State())?;
                let name = com(t.Name())?.to_string();
                let enabled = com(t.Enabled())?.0 != 0;
                let xml = if listing.needs_xml(&name, st, enabled) {
                    com(t.Xml())?.to_string()
                } else {
                    String::new()
                };
                tasks.push(Task {
                    name,
                    xml,
                    enabled,
                    running: running(st),
                });
            }
            Ok(tasks)
        }
    }
    fn registered(&self, name: &str) -> R<IRegisteredTask> {
        unsafe {
            resolve_task(self.0.GetTask(&BSTR::from(name)), || {
                let path = com(self.0.Path())?.to_string();
                Self::open_folder(path.trim_start_matches('\\'), false).map(|_| ())
            })
        }
    }
    fn snapshot(t: &IRegisteredTask, name: &str) -> R<Task> {
        unsafe {
            check(com(t.Name())? == name, "TASK_ACTION")?;
            let running = named_running(com(t.State())?)?;
            Ok(Task {
                name: name.into(),
                xml: com(t.Xml())?.to_string(),
                enabled: com(t.Enabled())?.0 != 0,
                running,
            })
        }
    }
    pub fn get(&self, name: &str) -> R<Task> {
        Self::snapshot(&self.registered(name)?, name)
    }
    // Recheck the object we are about to change. A previous lookup by name
    // may have described a different task. The caller also verifies the result.
    pub fn disable_checked(&self, name: &str, verify: impl FnOnce(&Task) -> R<()>) -> R<()> {
        let task = self.registered(name)?;
        let current = Self::snapshot(&task, name)?;
        verify(&current)?;
        if current.enabled {
            unsafe { com(task.SetEnabled(VARIANT_FALSE))? }
        }
        Ok(())
    }
    pub fn register(&self, name: &str, xml: &str) -> R<()> {
        self.register_with(name, xml, TASK_CREATE_OR_UPDATE)
    }
    pub fn create(&self, name: &str, xml: &str) -> R<()> {
        self.register_with(name, xml, TASK_CREATE)
    }
    fn register_with(&self, name: &str, xml: &str, flags: TASK_CREATION) -> R<()> {
        let v = VARIANT::default();
        unsafe {
            com(self.0.RegisterTask(
                &BSTR::from(name),
                &BSTR::from(xml),
                flags.0,
                &v,
                &v,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &v,
            ))?;
        }
        Ok(())
    }
    pub fn disable(&self, name: &str) -> R<()> {
        unsafe { com(com(self.0.GetTask(&BSTR::from(name)))?.SetEnabled(VARIANT_FALSE)) }
    }
    pub fn delete(&self, name: &str) -> R<()> {
        unsafe { com(self.0.DeleteTask(&BSTR::from(name), 0)) }
    }
    pub fn shortcut(&self, bin: &Path, link: &Path) -> R<()> {
        unsafe {
            let obj: IShellLinkW = com(CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER))?;
            com(obj.SetPath(PCWSTR(wide(string(bin)?).as_ptr())))?;
            com(obj.SetArguments(PCWSTR(wide("ui").as_ptr())))?;
            com(obj.SetWorkingDirectory(PCWSTR(wide(string(&root()?)?).as_ptr())))?;
            let data: IPersistFile = com(obj.cast())?;
            com(data.Save(PCWSTR(wide(string(link)?).as_ptr()), true))
        }
    }
}
pub fn args(file: Option<&Path>) -> R<String> {
    Ok(if let Some(p) = file {
        format!("run --manifest \"{}\" --live", string(p)?)
    } else {
        "sync --scheduled".into()
    })
}
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
/// A reservation starts at t-525 and repeats every minute until t-45, so a start
/// lost to a restart, a late login or a late wake is followed by another one.
/// The duration ends with the trigger at t-15. It must never stop a running
/// guard, which may be waiting for the answer to a request.
pub fn xml(bin: &Path, job: Option<(&Path, i64)>) -> R<String> {
    let who = sid()?;
    let (triggers, extra, limit) = if let Some((_, t)) = job {
        (
            format!(
                "<TimeTrigger><StartBoundary>{}</StartBoundary><EndBoundary>{}</EndBoundary><Repetition><Interval>PT1M</Interval><Duration>PT8M30S</Duration><StopAtDurationEnd>false</StopAtDurationEnd></Repetition></TimeTrigger>",
                utc(t - 525),
                utc(t - 15)
            ),
            "<AllowStartOnDemand>false</AllowStartOnDemand><WakeToRun>true</WakeToRun>",
            15,
        )
    } else {
        (
            format!(
                "<LogonTrigger><UserId>{who}</UserId></LogonTrigger><TimeTrigger><StartBoundary>{}</StartBoundary><Repetition><Interval>PT30M</Interval><StopAtDurationEnd>true</StopAtDurationEnd></Repetition></TimeTrigger>",
                utc(now() + 180)
            ),
            "",
            5,
        )
    };
    let cmd = esc(string(bin)?);
    let arg = esc(&args(job.map(|v| v.0))?);
    let dir = esc(string(&root()?)?);
    Ok(format!(
        r#"<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<Principals><Principal id="Author"><UserId>{who}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings>{extra}<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT{limit}M</ExecutionTimeLimit><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><StartWhenAvailable>true</StartWhenAvailable><UseUnifiedSchedulingEngine>true</UseUnifiedSchedulingEngine></Settings>
<Triggers>{triggers}</Triggers>
<Actions Context="Author"><Exec><Command>{cmd}</Command><Arguments>{arg}</Arguments><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions></Task>"#
    ))
}
/// The reservation as beta.7 registered it, with a single start.
#[cfg(test)]
pub fn beta7_xml(bin: &Path, job: (&Path, i64)) -> R<String> {
    let xml = xml(bin, Some(job))?;
    let (head, rest) = xml.split_once("<Repetition>").ok_or("TASK_XML")?;
    let (_, tail) = rest.split_once("</Repetition>").ok_or("TASK_XML")?;
    Ok(format!("{head}{tail}"))
}
fn child<'a, 'i>(node: roxmltree::Node<'a, 'i>, tag: &str) -> Option<roxmltree::Node<'a, 'i>> {
    node.children().find(|n| n.has_tag_name(tag))
}
/// Every required element exactly once, each optional one at most once, no others.
fn only(node: roxmltree::Node, required: &[&str], optional: &[&str]) -> bool {
    let names: Vec<_> = node
        .children()
        .filter(|n| n.is_element())
        .map(|n| n.tag_name().name())
        .collect();
    let count = |tag: &&str| names.iter().filter(|n| *n == tag).count();
    names
        .iter()
        .all(|n| required.contains(n) || optional.contains(n))
        && required.iter().all(|tag| count(tag) == 1)
        && optional.iter().all(|tag| count(tag) <= 1)
}
/// Hours, minutes and seconds of an XML duration. Other forms are rejected.
fn seconds(text: &str) -> Option<i64> {
    let mut rest = text.strip_prefix("PT").filter(|s| !s.is_empty())?;
    let mut total = 0;
    for (unit, size) in [('H', 3600), ('M', 60), ('S', 1)] {
        if let Some((n, tail)) = rest.split_once(unit) {
            if !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            total += i64::from(n.parse::<u32>().ok()?) * size;
            rest = tail;
        }
    }
    rest.is_empty().then_some(total)
}
/// The trigger must be the one written by xml(). Windows may reorder elements,
/// spell a duration differently or write a default value. Nothing else may differ.
fn repeats_until_cutoff(doc: &roxmltree::Document) -> bool {
    let Some(trigger) = doc.descendants().find(|n| n.has_tag_name("TimeTrigger")) else {
        return false;
    };
    let Some(repetition) = child(trigger, "Repetition") else {
        return false;
    };
    let length = |tag: &str| {
        child(repetition, tag)
            .and_then(|n| n.text())
            .and_then(seconds)
    };
    let default = |node: roxmltree::Node, tag: &str, value: &str| {
        child(node, tag).is_none_or(|n| n.text() == Some(value))
    };
    only(
        trigger,
        &["StartBoundary", "EndBoundary", "Repetition"],
        &["Enabled"],
    ) && default(trigger, "Enabled", "true")
        && only(
            repetition,
            &["Interval", "Duration"],
            &["StopAtDurationEnd"],
        )
        && default(repetition, "StopAtDurationEnd", "false")
        && length("Interval") == Some(60)
        && length("Duration") == Some(525 - 15)
}
/// The switch that Windows writes into the settings when a task is disabled.
fn off_switch(xml: &str) -> Option<std::ops::Range<usize>> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    child(doc.root_element(), "Settings")?
        .children()
        .find(|n| n.has_tag_name("Enabled") && n.text() == Some("false"))
        .map(|n| n.range())
}
impl Task {
    /// A task as its saved definition would register it.
    pub fn stored(name: &str, xml: &str) -> Self {
        Self {
            name: name.into(),
            xml: xml.into(),
            enabled: off_switch(xml).is_none(),
            running: false,
        }
    }
    /// The same task before it was disabled. Only the switch itself is dropped, so
    /// verify still rejects any other change, including a disabled trigger.
    pub fn switched_on(&self) -> R<Self> {
        let mut xml = self.xml.clone();
        if !self.enabled {
            xml.replace_range(off_switch(&xml).ok_or("TASK_SETTINGS")?, "");
        }
        Ok(Self {
            name: self.name.clone(),
            xml,
            enabled: true,
            running: self.running,
        })
    }
    /// Accepts only what this version registers. A native reservation must repeat
    /// until the cutoff. One of the Python runner, given by legacy, starts once.
    pub fn verify(&self, bin: &Path, job: Option<(&Path, i64)>, legacy: Option<&str>) -> R<()> {
        self.contract(bin, job, legacy, legacy.is_none())
    }
    /// Accepts only a native reservation with a single start, as in beta.7.
    pub fn verify_beta7(&self, bin: &Path, job: (&Path, i64)) -> R<()> {
        self.contract(bin, Some(job), None, false)
    }
    /// For installation and recovery, which can meet a reservation of this version
    /// or of beta.7. It must match one of them in full. The guard must use verify.
    pub fn verify_installed(&self, bin: &Path, job: (&Path, i64)) -> R<()> {
        self.verify(bin, Some(job), None)
            .or_else(|code| self.verify_beta7(bin, job).map_err(|_| code))
    }
    fn contract(
        &self,
        bin: &Path,
        job: Option<(&Path, i64)>,
        legacy: Option<&str>,
        repeating: bool,
    ) -> R<()> {
        let doc = roxmltree::Document::parse(&self.xml).map_err(|_| "TASK_XML")?;
        let nodes = |tag: &str| doc.descendants().filter(|n| n.has_tag_name(tag)).count();
        let val = |tag: &str| {
            doc.descendants()
                .find(|n| n.has_tag_name(tag))
                .and_then(|n| n.text())
                .unwrap_or("")
        };
        let count = |tag: &str| {
            doc.descendants()
                .find(|n| n.has_tag_name(tag))
                .map(|n| n.children().filter(|x| x.is_element()).count())
        };
        let arg = args(job.map(|v| v.0))?;
        let who = sid()?;
        let expected = if let Some(script) = legacy {
            let p = Path::new(script);
            let h = hash(p)?;
            check(
                p.parent() == Some(&root()?.join("runners"))
                    && string(p)?.ends_with(&format!("-{h}.py"))
                    && matches!(
                        Path::new(val("Command"))
                            .file_name()
                            .and_then(|x| x.to_str()),
                        Some("pythonw.exe" | "python.exe")
                    ),
                "LEGACY",
            )?;
            format!("\"{script}\" {arg}")
        } else {
            check(val("Command") == string(bin)?, "TASK_COMMAND")?;
            arg
        };
        check(
            self.enabled
                && nodes("Actions") == 1
                && count("Actions") == Some(1)
                && nodes("Exec") == 1
                && count("Exec") == Some(3)
                && val("Arguments") == expected
                && val("WorkingDirectory") == string(&root()?)?,
            "TASK_ACTION",
        )?;
        let user = doc
            .descendants()
            .find(|n| n.has_tag_name("Principal"))
            .and_then(|n| n.children().find(|v| v.has_tag_name("UserId")))
            .and_then(|n| n.text());
        check(
            nodes("Principal") == 1
                && user == Some(&who)
                && val("LogonType") == "InteractiveToken"
                && matches!(val("RunLevel"), "" | "LeastPrivilege")
                && val("MultipleInstancesPolicy") == "IgnoreNew"
                && val("StartWhenAvailable") == "true"
                && val("DisallowStartIfOnBatteries") == "false"
                && val("StopIfGoingOnBatteries") == "false"
                && nodes("TimeTrigger") == 1
                && nodes("Delay") == 0
                && nodes("RandomDelay") == 0
                && !doc
                    .descendants()
                    .any(|n| n.has_tag_name("Enabled") && n.text() == Some("false")),
            "TASK_SETTINGS",
        )?;
        if let Some((_, t)) = job {
            let trigger = if repeating {
                nodes("Repetition") == 1
                    && repeats_until_cutoff(&doc)
                    // Nothing else may stop, restart or remove the task.
                    && nodes("ExecutionTimeLimit") == 1
                    && nodes("RestartOnFailure") == 0
                    && nodes("DeleteExpiredTaskAfter") == 0
                    && matches!(val("RunOnlyIfIdle"), "" | "false")
            } else {
                nodes("Repetition") == 0
            };
            check(
                count("Triggers") == Some(1)
                    && trigger
                    && val("AllowStartOnDemand") == "false"
                    && val("WakeToRun") == "true"
                    && val("ExecutionTimeLimit") == "PT15M"
                    && epoch(val("StartBoundary"))? == t - 525
                    && epoch(val("EndBoundary"))? == t - 15,
                "TASK_TIME",
            )
        } else {
            let login = doc
                .descendants()
                .find(|n| n.has_tag_name("LogonTrigger"))
                .and_then(|n| n.children().find(|v| v.has_tag_name("UserId")))
                .and_then(|n| n.text())
                .ok_or("TASK_SYNC")?;
            let user_name = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap_or_default(),
                std::env::var("USERNAME").unwrap_or_default()
            );
            check(
                (login == who || login.eq_ignore_ascii_case(&user_name))
                    && count("Triggers") == Some(2)
                    && nodes("LogonTrigger") == 1
                    && nodes("EndBoundary") == 0
                    && nodes("Repetition") == 1
                    && doc
                        .descendants()
                        .find(|n| n.has_tag_name("TimeTrigger"))
                        .and_then(|n| n.children().find(|v| v.has_tag_name("Repetition")))
                        .is_some_and(|r| !r.children().any(|n| n.has_tag_name("Duration")))
                    && val("Interval") == "PT30M"
                    && val("ExecutionTimeLimit") == "PT5M"
                    && val("WakeToRun") != "true",
                "TASK_SYNC",
            )
        }
    }
    pub fn script(&self) -> R<String> {
        let doc = roxmltree::Document::parse(&self.xml).map_err(|_| "TASK_XML")?;
        let arg = doc
            .descendants()
            .find(|n| n.has_tag_name("Arguments"))
            .and_then(|n| n.text())
            .ok_or("LEGACY")?;
        Ok(arg
            .strip_prefix('"')
            .and_then(|s| s.split_once('"'))
            .ok_or("LEGACY")?
            .0
            .into())
    }
}
#[test]
fn task_contract() {
    let bin = Path::new(r"C:\test & dir\app.exe");
    let p = Path::new(r"C:\test & dir\a.json");
    for job in [None, Some((p, 2000000000))] {
        let mut t = Task {
            name: "sample".into(),
            enabled: true,
            running: false,
            xml: xml(bin, job).unwrap(),
        };
        t.verify(bin, job, None).unwrap();
        if job.is_none() {
            t.xml = t.xml.replace(
                "</Settings>",
                "<IdleSettings><Duration>PT10M</Duration></IdleSettings></Settings>",
            );
            t.verify(bin, job, None).unwrap();
            let before = t.xml.clone();
            t.xml = t
                .xml
                .replace("</Repetition>", "<Duration>PT1H</Duration></Repetition>");
            assert!(t.verify(bin, job, None).is_err());
            t.xml = before;
        }
        t.xml = t.xml.replace("LeastPrivilege", "HighestAvailable");
        assert!(t.verify(bin, job, None).is_err())
    }
}
#[cfg(test)]
mod tests;
