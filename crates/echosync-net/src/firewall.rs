//! Whether the Windows firewall lets senders reach this program, and the
//! rule that allows it.
//!
//! A receiver needs incoming UDP, on its port and on the random one a
//! pairing code names, so the rule is for the program, not for a port.
//! Reading the rules needs no rights; changing them needs an administrator:
//! the installer, or [`ask_to_allow`], which starts this program again with
//! [`ALLOW_ARG`] through a UAC prompt.

/// Makes a program call [`allow`] and exit (elevated).
pub const ALLOW_ARG: &str = "--allow-firewall";
/// Makes a program call [`remove`] and exit (elevated).
pub const REMOVE_ARG: &str = "--remove-firewall";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Senders can reach this program (or the firewall is off).
    Allowed,
    /// No rule for this program: incoming packets are dropped.
    NoRule,
    /// A rule blocks it. Windows adds one when its "allow this app" question
    /// is cancelled.
    Blocked,
}

/// An enabled rule for incoming traffic.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Rule {
    /// The program it is for; empty: any.
    program: String,
    /// IP protocol number; 256: any.
    protocol: i32,
    /// "*", or ports and ranges; empty: any.
    ports: String,
    /// Bits of the network profiles it applies to.
    profiles: i32,
    allow: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Rule {
    /// Whether it decides about UDP to `program` on `port`, in one of the
    /// `active` profiles. A rule for any program counts only if it names the
    /// port: the others are for one service or store app, which is not read.
    fn concerns(&self, program: &str, port: u16, active: i32) -> bool {
        const UDP: i32 = 17;
        const ANY: i32 = 256;
        let every_port = matches!(self.ports.as_str(), "" | "*");
        self.profiles & active != 0
            && (self.protocol == UDP || self.protocol == ANY)
            && if self.program.is_empty() {
                !every_port && self.names_port(port)
            } else {
                self.program.eq_ignore_ascii_case(program) && (every_port || self.names_port(port))
            }
    }

    /// `ports` like "80,443,5000-5010".
    fn names_port(&self, port: u16) -> bool {
        self.ports.split(',').any(|p| {
            let (from, to) = p.split_once('-').unwrap_or((p, p));
            let n = |s: &str| s.trim().parse::<u16>();
            matches!((n(from), n(to)), (Ok(a), Ok(b)) if (a..=b).contains(&port))
        })
    }
}

/// What the rules mean for `program` receiving on `port`. A blocking rule wins over any other,
/// and every active profile must be allowed: which one a sender comes in by
/// is not known.
#[cfg_attr(not(windows), allow(dead_code))]
fn access(rules: &[Rule], program: &str, port: u16, active: i32) -> Access {
    let mine: Vec<&Rule> = rules
        .iter()
        .filter(|r| r.concerns(program, port, active))
        .collect();
    if mine.iter().any(|r| !r.allow) {
        return Access::Blocked;
    }
    let allowed = mine.iter().fold(0, |bits, r| bits | r.profiles);
    if allowed & active == active {
        Access::Allowed
    } else {
        Access::NoRule
    }
}

#[cfg(windows)]
pub use windows_impl::{allow, ask_to_allow, check, remove};

/// For the start of `main`: if the program was started only to change the
/// firewall ([`ALLOW_ARG`], [`REMOVE_ARG`]), does it and returns the exit
/// code to end with.
pub fn handle_args() -> Option<u8> {
    let arg = std::env::args().nth(1)?;
    if arg != ALLOW_ARG && arg != REMOVE_ARG {
        return None;
    }
    #[cfg(windows)]
    let done = if arg == ALLOW_ARG { allow() } else { remove() };
    #[cfg(not(windows))]
    let done: Result<(), String> = Err("only for Windows".into());
    Some(match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    })
}

#[cfg(windows)]
mod windows_impl {
    use super::{access, Access, Rule, ALLOW_ARG};
    use windows::core::{Interface, BSTR, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, VARIANT_FALSE, VARIANT_TRUE};
    use windows::Win32::NetworkManagement::WindowsFirewall::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};

    type Result<T> = std::result::Result<T, String>;

    fn err(e: windows::core::Error) -> String {
        format!("Windows firewall: {e}")
    }

    /// Runs `f` on its own thread, so COM can be set up there as needed
    /// whatever the caller's thread uses.
    fn with_com<T: Send + 'static>(
        f: impl FnOnce() -> windows::core::Result<T> + Send + 'static,
    ) -> Result<T> {
        std::thread::Builder::new()
            .name("firewall".into())
            .spawn(move || {
                // SAFETY: a fresh thread. Never uninitialized: it ends here.
                unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
                f()
            })
            .map_err(|e| format!("cannot spawn a thread: {e}"))?
            .join()
            .map_err(|_| "reading the firewall rules panicked".to_string())?
            .map_err(err)
    }

    fn policy() -> windows::core::Result<INetFwPolicy2> {
        // SAFETY: COM is initialized on this thread (`with_com`).
        unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
    }

    fn program() -> Result<String> {
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .map_err(|e| format!("this program's path: {e}"))
    }

    /// Every enabled rule for incoming traffic, with its COM object.
    fn inbound(policy: &INetFwPolicy2) -> windows::core::Result<Vec<(INetFwRule, Rule)>> {
        let mut out = Vec::new();
        // SAFETY: plain COM calls on live interfaces.
        unsafe {
            let list: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
            loop {
                let mut item = [VARIANT::default()];
                let mut got = 0;
                if list.Next(&mut item, &mut got).is_err() || got == 0 {
                    return Ok(out);
                }
                let Ok(rule) = windows::core::IUnknown::try_from(&item[0])
                    .and_then(|u| u.cast::<INetFwRule>())
                else {
                    continue;
                };
                if !rule.Enabled()?.as_bool() || rule.Direction()? != NET_FW_RULE_DIR_IN {
                    continue;
                }
                let r = Rule {
                    program: rule.ApplicationName().unwrap_or_default().to_string(),
                    protocol: rule.Protocol()?,
                    ports: rule.LocalPorts().unwrap_or_default().to_string(),
                    profiles: rule.Profiles()?,
                    allow: rule.Action()? == NET_FW_ACTION_ALLOW,
                };
                out.push((rule, r));
            }
        }
    }

    /// Whether senders can reach this program on `port`. Takes a few
    /// hundred ms at most.
    pub fn check(port: u16) -> Result<Access> {
        let program = program()?;
        with_com(move || {
            let policy = policy()?;
            // SAFETY: plain COM calls on a live interface.
            let active = unsafe {
                let all = policy.CurrentProfileTypes()?;
                [
                    NET_FW_PROFILE2_DOMAIN,
                    NET_FW_PROFILE2_PRIVATE,
                    NET_FW_PROFILE2_PUBLIC,
                ]
                .into_iter()
                .filter(|p| all & p.0 != 0)
                // Off for this profile: nothing is dropped there.
                .filter(|p| policy.get_FirewallEnabled(*p).is_ok_and(|on| on.as_bool()))
                .fold(0, |bits, p| bits | p.0)
            };
            if active == 0 {
                return Ok(Access::Allowed);
            }
            let rules: Vec<Rule> = inbound(&policy)?.into_iter().map(|(_, r)| r).collect();
            Ok(access(&rules, &program, port, active))
        })
    }

    fn rule_name(program: &str) -> BSTR {
        BSTR::from(format!("EchoSync ({program})"))
    }

    /// Allows incoming UDP to this program on all networks, and switches off
    /// the rules that block it. Needs an administrator.
    pub fn allow() -> Result<()> {
        let program = program()?;
        with_com(move || {
            let policy = policy()?;
            for (rule, r) in inbound(&policy)? {
                if !r.allow && r.program.eq_ignore_ascii_case(&program) {
                    // SAFETY: a plain COM call on a live interface.
                    unsafe { rule.SetEnabled(VARIANT_FALSE)? };
                }
            }
            // SAFETY: plain COM calls on live interfaces.
            unsafe {
                let rules = policy.Rules()?;
                // Not twice after an update.
                let _ = rules.Remove(&rule_name(&program));
                let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
                rule.SetName(&rule_name(&program))?;
                rule.SetDescription(&BSTR::from("Lets other devices send audio to this one."))?;
                rule.SetApplicationName(&BSTR::from(program))?;
                rule.SetProtocol(NET_FW_IP_PROTOCOL_UDP.0)?;
                rule.SetDirection(NET_FW_RULE_DIR_IN)?;
                rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
                rule.SetAction(NET_FW_ACTION_ALLOW)?;
                rule.SetEnabled(VARIANT_TRUE)?;
                rules.Add(&rule)
            }
        })
    }

    /// Removes the rule [`allow`] added. Needs an administrator.
    pub fn remove() -> Result<()> {
        let program = program()?;
        // SAFETY: plain COM calls on live interfaces.
        with_com(move || unsafe { policy()?.Rules()?.Remove(&rule_name(&program)) })
    }

    /// Runs this program elevated with [`ALLOW_ARG`] and waits for it: the
    /// user sees one UAC prompt. An error if they refuse.
    pub fn ask_to_allow() -> Result<()> {
        let file = HSTRING::from(program()?);
        let args = HSTRING::from(ALLOW_ARG);
        let verb = HSTRING::from("runas");
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(args.as_ptr()),
            ..Default::default()
        };
        // SAFETY: the strings outlive the calls; the handle is ours to close.
        unsafe {
            ShellExecuteExW(&mut info).map_err(|e| format!("not allowed: {}", e.message()))?;
            WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 1;
            let got = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            got.map_err(err)?;
            if code == 0 {
                Ok(())
            } else {
                Err("the firewall rule could not be added".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: i32 = 2;
    const PUBLIC: i32 = 4;
    const ALL: i32 = i32::MAX;

    const PORT: u16 = 47000;

    fn access(rules: &[Rule], program: &str, active: i32) -> Access {
        super::access(rules, program, PORT, active)
    }

    fn rule(program: &str, allow: bool, profiles: i32) -> Rule {
        Rule {
            program: program.into(),
            protocol: 17,
            ports: "*".into(),
            profiles,
            allow,
        }
    }

    #[test]
    fn a_rule_for_the_program_allows_it() {
        let rules = [rule(r"C:\Apps\EchoSync.exe", true, ALL)];
        assert_eq!(
            access(&rules, r"c:\apps\echosync.exe", PUBLIC),
            Access::Allowed
        );
        assert_eq!(access(&rules, r"C:\other.exe", PUBLIC), Access::NoRule);
    }

    #[test]
    fn a_blocking_rule_wins() {
        let rules = [rule("a.exe", true, ALL), rule("a.exe", false, PUBLIC)];
        assert_eq!(access(&rules, "a.exe", PUBLIC), Access::Blocked);
        assert_eq!(access(&rules, "a.exe", PRIVATE), Access::Allowed);
    }

    #[test]
    fn every_active_network_must_be_allowed() {
        let rules = [rule("a.exe", true, PRIVATE)];
        assert_eq!(access(&rules, "a.exe", PRIVATE), Access::Allowed);
        assert_eq!(access(&rules, "a.exe", PRIVATE | PUBLIC), Access::NoRule);
    }

    #[test]
    fn protocol_and_port_must_match() {
        let tcp = Rule {
            protocol: 6,
            ..rule("a.exe", true, ALL)
        };
        assert_eq!(access(&[tcp], "a.exe", PUBLIC), Access::NoRule);
        let ports = |program: &str, ports: &str| {
            let r = Rule {
                ports: ports.into(),
                ..rule(program, true, ALL)
            };
            access(&[r], "a.exe", PUBLIC)
        };
        assert_eq!(ports("a.exe", "5353, 46990-47010"), Access::Allowed);
        assert_eq!(ports("a.exe", "5353"), Access::NoRule);
        // Opened by hand for any program.
        assert_eq!(ports("", "47000"), Access::Allowed);
        // For any port too: a store app's or a service's rule.
        assert_eq!(ports("", "*"), Access::NoRule);
    }

    #[cfg(windows)]
    #[test]
    fn reads_this_machines_rules() {
        check(PORT).unwrap();
    }
}
