//! `t3 service protect` (`cloud/serviceProtection.ts`): systemd drop-ins that reserve memory for
//! the server and make the out-of-memory killer pick agents first.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::Failure;

use super::manager::{RESTORE_OOMD_WATCH, Runner, UNIT_FILE};

const DROP_IN: &str = "90-t3code-protect.conf";
const REMOTE_ACCESS_UNITS: [&str; 3] = ["tailscaled.service", "ssh.service", "sshd.service"];
/// Covers app.slice (the server's 1536M) and init.scope (the user manager's 256M).
const USER_CHAIN_LOW: &str = "MemoryLow=2G";
/// Near the floor, but unlike -1000 the kernel can still kill it as a last resort.
const PROTECTED_OOM_SCORE: &str = "OOMScoreAdjust=-900";
const TIMEOUT: Duration = Duration::from_secs(30);

/// The folders and the privileged runner a protection uses, so tests bring their own.
pub struct System<'a> {
    pub runner: &'a dyn Runner,
    pub unit_dir: PathBuf,
    pub cgroups: PathBuf,
    pub proc: PathBuf,
    /// Runs a script as root on the user's terminal and answers its exit code.
    pub privileged: &'a dyn Fn(&str) -> Option<i32>,
}

/// `sudo /bin/sh -c <script>`, which asks for the password on this terminal.
pub fn sudo(script: &str) -> Option<i32> {
    let status = std::process::Command::new("sudo")
        .args(["/bin/sh", "-c", script])
        .status()
        .ok()?;
    Some(status.code().unwrap_or(-1))
}

#[derive(Debug, Clone)]
pub struct DropIn {
    unit: String,
    pub path: String,
    contents: String,
    /// Host-wide, so undo keeps it while another user's protection remains.
    pub shared: bool,
}

impl DropIn {
    fn new(directory: &str, unit: &str, section: &str, properties: &[&str], shared: bool) -> Self {
        Self {
            unit: unit.to_owned(),
            path: format!("{directory}/{unit}.d/{DROP_IN}"),
            contents: format!("[{section}]\n{}\n", properties.join("\n")),
            shared,
        }
    }

    fn directory(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }

    /// The line that shows this file and what it sets.
    pub fn shown(&self) -> String {
        let settings: Vec<&str> = self.contents.trim_end().split('\n').skip(1).collect();
        format!("  {}: {}", self.path, settings.join(" "))
    }
}

pub struct Plan {
    system_unit_dir: String,
    /// Written through sudo.
    pub system: Vec<DropIn>,
    /// Written before the manager's own score drops. Unset, a user manager hands its services its
    /// own score plus 100: -800 once it runs at -900.
    pub manager_defaults: DropIn,
    pub user: Vec<DropIn>,
    /// System units whose running main process takes its configured OOM score at once.
    oom_units: Vec<String>,
}

/// Memory protection only reaches the server when every ancestor cgroup grants it, and only root
/// can grant it on user.slice and the user manager.
pub fn plan(system_unit_dir: &Path, uid: u32, user_unit_dir: &str, remote: &[&str]) -> Plan {
    let root = system_unit_dir.to_string_lossy().into_owned();
    let manager = format!("user@{uid}.service");
    let user_slice = format!("user-{uid}.slice");
    let mut system = vec![
        DropIn::new(&root, "user.slice", "Slice", &[USER_CHAIN_LOW], true),
        DropIn::new(&root, &user_slice, "Slice", &[USER_CHAIN_LOW], false),
        DropIn::new(
            &root,
            &manager,
            "Service",
            &[USER_CHAIN_LOW, PROTECTED_OOM_SCORE],
            false,
        ),
    ];
    if !remote.is_empty() {
        system.push(DropIn::new(
            &root,
            "system.slice",
            "Slice",
            &["MemoryLow=512M"],
            true,
        ));
    }
    system.extend(remote.iter().map(|unit| {
        let properties = ["MemoryLow=256M", PROTECTED_OOM_SCORE];
        DropIn::new(&root, unit, "Service", &properties, true)
    }));
    let user = |unit: &str, section: &str, property: &str| {
        DropIn::new(user_unit_dir, unit, section, &[property], false)
    };
    let systemd_dir = user_unit_dir.strip_suffix("/user").unwrap_or(user_unit_dir);
    Plan {
        system,
        manager_defaults: DropIn {
            unit: "user.conf".into(),
            path: format!("{systemd_dir}/user.conf.d/{DROP_IN}"),
            contents: "[Manager]\nDefaultOOMScoreAdjust=200\n".into(),
            shared: false,
        },
        user: vec![
            user("app.slice", "Slice", "MemoryLow=1536M"),
            user("init.scope", "Scope", "MemoryLow=256M"),
            user(UNIT_FILE, "Service", PROTECTED_OOM_SCORE),
        ],
        oom_units: std::iter::once(manager)
            .chain(remote.iter().map(|&unit| unit.to_owned()))
            .collect(),
        system_unit_dir: root,
    }
}

/// The plan for everything `t3 service protect` can have written.
pub fn full_plan(system_unit_dir: &Path, uid: u32, user_unit_dir: &str) -> Plan {
    plan(system_unit_dir, uid, user_unit_dir, &REMOTE_ACCESS_UNITS)
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn removal<'a>(drop_ins: impl Iterator<Item = &'a DropIn>, indent: &str) -> Vec<String> {
    drop_ins
        .flat_map(|drop_in| {
            [
                format!("{indent}rm -f {}", quote(&drop_in.path)),
                format!(
                    "{indent}rmdir {} 2>/dev/null || true",
                    quote(drop_in.directory())
                ),
            ]
        })
        .collect()
}

fn privileged_script(plan: &Plan, undo: bool) -> String {
    let mut lines = vec!["set -e".to_owned()];
    if undo {
        lines.extend(removal(plan.system.iter().filter(|it| !it.shared), ""));
        let root = quote(&plan.system_unit_dir);
        lines.push(format!("set -- {root}/user@*.service.d/{DROP_IN}"));
        lines.push("if [ ! -e \"$1\" ]; then".into());
        lines.extend(removal(plan.system.iter().filter(|it| it.shared), "  "));
        lines.push("fi".into());
    } else {
        for drop_in in &plan.system {
            lines.push(format!("mkdir -p {}", quote(drop_in.directory())));
            lines.push(format!("cat >{} <<'T3CODE_PROTECT'", quote(&drop_in.path)));
            lines.push(drop_in.contents.trim_end().to_owned());
            lines.push("T3CODE_PROTECT".into());
        }
    }
    let units: Vec<String> = plan.oom_units.iter().map(|unit| quote(unit)).collect();
    lines.push("systemctl daemon-reload".into());
    // OOMScoreAdjust applies at exec; this gives running main processes the configured score.
    lines.push(format!("for unit in {}; do", units.join(" ")));
    lines.push(
        r#"  pid=$(systemctl show --property=MainPID --value "$unit")
  if [ "${pid:-0}" -gt 0 ]; then
    systemctl show --property=OOMScoreAdjust --value "$unit" >"/proc/$pid/oom_score_adj" || true
  fi
done
"#
        .into(),
    );
    lines.join("\n")
}

fn could_not(step: &str, code: Option<i32>) -> Failure {
    let code = code
        .map(|code| format!(" (exit code {code})"))
        .unwrap_or_default();
    Failure::error("ServiceProtectionError", format!("Could not {step}{code}."))
}

/// `KEY=value` blocks of `systemctl show`, one map per unit.
fn units(text: &str) -> Vec<Vec<(&str, &str)>> {
    let mut units = vec![Vec::new()];
    for line in text.lines() {
        if line.trim().is_empty() {
            units.push(Vec::new());
        } else if let (Some(pair), Some(unit)) = (line.split_once('='), units.last_mut()) {
            unit.push(pair);
        }
    }
    units.retain(|unit| !unit.is_empty());
    units
}

fn value<'a>(unit: &[(&str, &'a str)], name: &str) -> &'a str {
    let found = unit.iter().rev().find(|(key, _)| *key == name);
    found.map_or("", |(_, value)| value)
}

/// What the kernel applies to the running service, whoever configured it.
pub struct State {
    pub memory_controller: bool,
    /// The first cgroup from the top that grants the server no memory protection.
    pub unprotected: Option<String>,
    pub oom_score: Option<String>,
    pub set_by_protect: bool,
}

impl System<'_> {
    fn run(&self, step: &str, command: &str, args: &[&str]) -> Result<String, Failure> {
        match self.runner.run(command, args, &[], TIMEOUT) {
            Some(ran) if ran.code == 0 => Ok(ran.stdout),
            ran => Err(could_not(step, ran.map(|ran| ran.code))),
        }
    }

    /// Loaded remote-access units by canonical name, so an alias counts once; `None` when there
    /// is no systemd system manager to ask.
    pub fn remote_access_units(&self) -> Option<Vec<&'static str>> {
        let mut args = vec!["show", "--property=Id,LoadState"];
        args.extend(REMOTE_ACCESS_UNITS);
        let shown = self
            .run("list remote-access services", "systemctl", &args)
            .ok()?;
        let mut found = Vec::new();
        for unit in units(&shown) {
            let id = value(&unit, "Id");
            let known = REMOTE_ACCESS_UNITS.iter().find(|&&known| known == id);
            if let Some(&known) = known
                && value(&unit, "LoadState") == "loaded"
                && !found.contains(&known)
            {
                found.push(known);
            }
        }
        Some(found)
    }

    /// False when the kernel lacks the memory cgroup controller (Raspberry Pi OS disables it by
    /// default), so only OOM scores can apply. True when unknown.
    pub fn memory_controller(&self) -> bool {
        std::fs::read_to_string(self.cgroups.join("cgroup.controllers")).map_or(true, |text| {
            text.split_whitespace().any(|it| it == "memory")
        })
    }

    fn reload_user_manager(&self) -> Result<(), Failure> {
        self.run(
            "reload systemd user units",
            "systemctl",
            &["--user", "daemon-reload"],
        )?;
        let _ = self.run("", "/bin/sh", &["-c", RESTORE_OOMD_WATCH]);
        Ok(())
    }

    fn write(drop_ins: &[DropIn]) -> Result<(), Failure> {
        for drop_in in drop_ins {
            std::fs::create_dir_all(drop_in.directory())
                .and_then(|()| std::fs::write(&drop_in.path, &drop_in.contents))
                .map_err(|_| could_not("change systemd user settings", None))?;
        }
        Ok(())
    }

    fn remove(drop_ins: &[DropIn]) -> Result<(), Failure> {
        for drop_in in drop_ins {
            match std::fs::remove_file(&drop_in.path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(could_not("change systemd user settings", None));
                }
                _ => {}
            }
            let _ = std::fs::remove_dir(drop_in.directory());
        }
        Ok(())
    }

    fn run_privileged(&self, plan: &Plan, undo: bool) -> Result<(), Failure> {
        match (self.privileged)(&privileged_script(plan, undo)) {
            Some(0) => Ok(()),
            code => Err(could_not("change the system's service settings", code)),
        }
    }

    pub fn apply(&self, plan: &Plan) -> Result<(), Failure> {
        let defaults = std::slice::from_ref(&plan.manager_defaults);
        let had_defaults = Path::new(&plan.manager_defaults.path).exists();
        Self::write(defaults)?;
        self.run_privileged(plan, false).inspect_err(|_| {
            // A partial run may already have lowered the manager; its default must then stay.
            let manager = plan.system.iter().find(|it| it.unit.starts_with("user@"));
            let lowered = manager.is_some_and(|it| Path::new(&it.path).exists());
            if !had_defaults && !lowered {
                let _ = Self::remove(defaults);
            }
        })?;
        Self::write(&plan.user)?;
        self.reload_user_manager()
    }

    pub fn undo(&self, plan: &Plan) -> Result<(), Failure> {
        Self::remove(&plan.user)?;
        self.reload_user_manager()?;
        if !plan.system.is_empty() {
            self.run_privileged(plan, true)?;
        }
        Self::remove(std::slice::from_ref(&plan.manager_defaults))?;
        self.reload_user_manager()
    }

    pub fn state(&self, user_unit_dir: &str) -> Option<State> {
        let args = [
            "--user",
            "show",
            UNIT_FILE,
            "--property=ControlGroup,MainPID",
        ];
        let shown = self.run("", "systemctl", &args).ok()?;
        let unit = units(&shown).into_iter().next().unwrap_or_default();
        let groups: Vec<&str> = value(&unit, "ControlGroup")
            .split('/')
            .filter(|group| !group.is_empty())
            .collect();
        if groups.is_empty() {
            return None;
        }
        let read = |file: PathBuf| {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            text.trim().to_owned()
        };
        let memory_controller = self.memory_controller();
        let mut directory = self.cgroups.clone();
        let unprotected = groups.iter().find(|group| {
            directory.push(group);
            ["memory.low", "memory.min"]
                .iter()
                .all(|file| matches!(&*read(directory.join(file)), "" | "0"))
        });
        let pid = value(&unit, "MainPID").parse::<u32>().unwrap_or(0);
        let score = match pid {
            0 => String::new(),
            pid => read(self.proc.join(pid.to_string()).join("oom_score_adj")),
        };
        Some(State {
            unprotected: unprotected
                .filter(|_| memory_controller)
                .map(|&group| group.to_owned()),
            memory_controller,
            oom_score: Some(score).filter(|score| !score.is_empty()),
            set_by_protect: Path::new(user_unit_dir)
                .join(format!("{UNIT_FILE}.d"))
                .join(DROP_IN)
                .exists(),
        })
    }
}

/// The plan narrowed to drop-ins that exist, for undo.
pub fn installed(mut plan: Plan) -> Option<Plan> {
    let exists = |drop_in: &DropIn| Path::new(&drop_in.path).exists();
    plan.system.retain(exists);
    plan.user.retain(exists);
    let any = !plan.system.is_empty() || !plan.user.is_empty() || exists(&plan.manager_defaults);
    any.then_some(plan)
}
