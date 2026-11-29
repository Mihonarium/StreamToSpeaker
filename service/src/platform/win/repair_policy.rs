//! Decisions used by the installed driver helpers.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// Prefer the resolved executable, but keep the name Windows started when
/// its volume cannot resolve file names. Prefix conversion errors still matter.
pub(super) fn program_path(
    exe: &Path,
    canonical: std::io::Result<PathBuf>,
    ordinary: impl FnOnce(&Path) -> Result<PathBuf>,
) -> Result<PathBuf> {
    match canonical {
        Ok(path) => ordinary(&path),
        Err(_) => Ok(exe.to_path_buf()),
    }
}

#[derive(Clone, Copy)]
pub(super) enum DriverTool {
    PnpUtil,
    DevCon,
}

pub(super) fn find_active_endpoint(
    ids: impl Iterator<Item = anyhow::Result<String>>,
    parent: impl Fn(&str) -> anyhow::Result<Option<u32>>,
    accept: impl Fn(u32) -> bool,
) -> anyhow::Result<Option<String>> {
    let mut first_error = None;
    for id in ids {
        let reading = id.and_then(|id| Ok(parent(&id)?.is_some_and(&accept).then_some(id)));
        match reading {
            Ok(Some(id)) => return Ok(Some(id)),
            Ok(None) => {}
            Err(error) => { first_error.get_or_insert(error); }
        }
    }
    first_error.map_or(Ok(None), Err)
}

/// An enabled device needs a restart if Windows reports a problem or its output is absent.
pub(super) fn needs_restart(
    problem: u32,
    has_active_endpoint: impl FnOnce() -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    Ok(problem != 0 || !has_active_endpoint()?)
}

impl DriverTool {
    pub(super) fn accepts(self, code: Option<i32>) -> bool {
        match self {
            // /install can report 259 after staging when no matching device needs this driver.
            Self::PnpUtil => matches!(code, Some(0 | 259 | 3010)),
            Self::DevCon => matches!(code, Some(0 | 1)),
        }
    }
}

/// Reap the tool on both completion and timeout. Its output goes straight to the run log.
pub(super) fn wait_for_tool(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            child.kill()?;
            child.wait()?;
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("Tool exceeded {limit:?}"),
            ));
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_keeps_its_folder_when_the_volume_cannot_resolve_names() {
        let exe = Path::new("chosen folder").join("stream-to-speaker.exe");
        let unresolved = Err(std::io::ErrorKind::Unsupported.into());
        assert_eq!(program_path(&exe, unresolved, |_| unreachable!()).unwrap(), exe);
        let target = Path::new("resolved folder").join("stream-to-speaker.exe");
        assert_eq!(program_path(&exe, Ok(target.clone()), |p| Ok(p.to_owned())).unwrap(), target);
        assert!(program_path(&exe, Ok(target), |_| anyhow::bail!("Ambiguous Windows install path")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_blocked_on_its_input_is_terminated_at_its_deadline() {
        use std::process::{Command, Stdio};
        use std::time::Duration;
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let error = wait_for_tool(&mut child, Duration::from_millis(20)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(!child.try_wait().unwrap().unwrap().success());
        let mut finished = Command::new("true").spawn().unwrap();
        assert!(wait_for_tool(&mut finished, Duration::from_secs(5))
            .unwrap()
            .success());
    }

    #[test]
    fn tool_exit_codes_depend_on_the_command() {
        for (code, pnp, devcon) in [
            (0, true, true),
            (1, false, true),
            (2, false, false),
            (259, true, false),
            (3010, true, false),
            (1641, false, false),
            (-1, false, false),
        ] {
            assert_eq!(DriverTool::PnpUtil.accepts(Some(code)), pnp);
            assert_eq!(DriverTool::DevCon.accepts(Some(code)), devcon);
        }
        assert!(!DriverTool::PnpUtil.accepts(None));
    }

    #[test]
    fn an_unreadable_endpoint_id_or_parent_prevents_a_restart() {
        for bad_id in [true, false] {
            for found in [false, true] {
                let first = if bad_id { Err(anyhow::anyhow!("read ID")) } else { Ok("unknown".into()) };
                let ids = [first, Ok("other".into())].into_iter().chain(found.then(|| Ok("ours".into())));
                let endpoint = find_active_endpoint(ids, |id| match id {
                    "unknown" => anyhow::bail!("read parent"),
                    "ours" => Ok(Some(42)),
                    _ => Ok(None),
                }, |node| node == 42);
                let restart = needs_restart(0, || Ok(endpoint?.is_some()));
                if found {
                    assert!(!restart.unwrap());
                } else {
                    assert_eq!(restart.unwrap_err().to_string(), if bad_id { "read ID" } else { "read parent" });
                }
            }
        }
    }

    #[test]
    fn an_enabled_device_with_no_endpoint_needs_a_restart_even_at_problem_code_zero() {
        assert!(needs_restart(0, || Ok(false)).unwrap());
        assert!(!needs_restart(0, || Ok(true)).unwrap());
        assert!(needs_restart(10, || panic!("device already reports a problem")).unwrap());
        assert!(needs_restart(0, || anyhow::bail!("endpoint read failed")).is_err());
    }
}
