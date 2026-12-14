//! Scheduler and shell access are confined to the calling COM apartment.
use crate::common::*;
use std::{path::Path, ptr::null_mut};
use windows::{
    Win32::{
        Foundation::VARIANT_FALSE,
        System::{Com::*, TaskScheduler::*, Variant::VARIANT},
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{BSTR, Interface, PCWSTR},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{Authorization::ConvertSidToStringSidW, *},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
pub const SYNC: &str = "ManagerSync";
pub const PREFIX: &str = r"\CodexResetCredit\";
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
thread_local! {static COM:bool=unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED).is_ok()};}
fn sid() -> R<String> {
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
        check(COM.with(|c| *c), "COM")?;
        unsafe {
            let s: ITaskService =
                com(CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER))?;
            let v = VARIANT::default();
            com(s.Connect(&v, &v, &v, &v))?;
            match s.GetFolder(&BSTR::from(r"\CodexResetCredit")) {
                Ok(f) => Ok(Self(f)),
                Err(_) if create => Ok(Self(com(com(s.GetFolder(&BSTR::from(r"\")))?
                    .CreateFolder(&BSTR::from("CodexResetCredit"), &v))?)),
                _ => Err("NOT_INSTALLED"),
            }
        }
    }
    pub fn list(&self) -> R<Vec<Task>> {
        unsafe {
            let items = com(self.0.GetTasks(1))?;
            let mut tasks = Vec::new();
            for i in 1..=com(items.Count())? {
                let t = com(items.get_Item(&VARIANT::from(i)))?;
                let st = com(t.State())?;
                tasks.push(Task {
                    name: com(t.Name())?.to_string(),
                    xml: com(t.Xml())?.to_string(),
                    enabled: com(t.Enabled())?.0 != 0,
                    running: st == TASK_STATE_RUNNING || st == TASK_STATE_QUEUED,
                });
            }
            Ok(tasks)
        }
    }
    pub fn get(&self, name: &str) -> R<Task> {
        unsafe {
            let t = self
                .0
                .GetTask(&BSTR::from(name))
                .map_err(|_| "MISSING_TASK")?;
            check(com(t.Name())? == name, "TASK_ACTION")?;
            let st = com(t.State())?;
            Ok(Task {
                name: name.into(),
                xml: com(t.Xml())?.to_string(),
                enabled: com(t.Enabled())?.0 != 0,
                running: st == TASK_STATE_RUNNING || st == TASK_STATE_QUEUED,
            })
        }
    }
    pub fn register(&self, name: &str, xml: &str) -> R<()> {
        let v = VARIANT::default();
        unsafe {
            com(self.0.RegisterTask(
                &BSTR::from(name),
                &BSTR::from(xml),
                TASK_CREATE_OR_UPDATE.0,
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
pub fn xml(bin: &Path, job: Option<(&Path, i64)>) -> R<String> {
    let who = sid()?;
    let (triggers, extra, limit) = if let Some((_, t)) = job {
        (
            format!(
                "<TimeTrigger><StartBoundary>{}</StartBoundary><EndBoundary>{}</EndBoundary></TimeTrigger>",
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
impl Task {
    pub fn verify(&self, bin: &Path, job: Option<(&Path, i64)>, legacy: Option<&str>) -> R<()> {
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
            check(
                count("Triggers") == Some(1)
                    && nodes("Repetition") == 0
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
