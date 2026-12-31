//! The step `service`: offer the runner as a user service (Enter: no).
//! It installs through [`service::install`] and never changes a unit that is there.

use std::io::Write;
use std::path::Path;

use super::{ask_for, exists, line, step, yes_no, Ask, Given, Question};
use crate::runner::service::{self, Host, Request, Surroundings};
use crate::runner::settings::Settings;

const ID: &str = "service";
const NO_FILE: &str = "there is no settings file, so there is nothing to start";
const UNUSABLE_FILE: &str =
    "the settings file cannot be used (`cosmea doctor` says why), so there is nothing to start";
const INSTALLED: &str = "already installed";
const NOT_INSTALLED: &str = "not installed (start the runner with `cosmea runner run`, or later `cosmea runner service install`)";
const PROMPT: &str = "Start the runner by itself when you log in (a service of this user)? [y/N] ";

/// Why the settings in `file` give a service of `server` nothing to start; None: they do.
/// `server` None: not known yet.
fn nothing_to_start(file: &Path, server: Option<&str>) -> Result<Option<String>, String> {
    if !exists(file)? {
        return Ok(Some(NO_FILE.into()));
    }
    let Ok(settings) = Settings::load(file) else {
        return Ok(Some(UNUSABLE_FILE.into()));
    };
    Ok(match (settings.server, server) {
        (Some(named), Some(server)) if named != server => Some(format!(
            "runner.toml names {named}, not {server} (`cosmea runner service install` installs the service for {named})"
        )),
        _ => None,
    })
}

/// Whether a unit file for `server` is there, as [`service::inspect`] sees it but without
/// asking the manager.
fn installed(host: &Host, server: &str) -> bool {
    std::fs::symlink_metadata(host.unit(server).path).is_ok()
}

/// The step. False: the service was wanted and could not be installed. The manager is asked
/// only about a unit that is there, or after a yes.
pub(super) fn offer(
    around: &Result<Surroundings, String>,
    server: &str,
    given: &Given,
    file: &Path,
    ask: &mut dyn Ask,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let skip = |out: &mut dyn Write, why: &str| {
        step(out, "skipped", ID, why);
        Ok(true)
    };
    if let Some(why) = nothing_to_start(file, Some(server))? {
        return skip(out, &why);
    }
    let Surroundings { host, manager } = match around {
        Ok(s) => s,
        Err(why) => return skip(out, why),
    };
    if installed(host, server) {
        let info = service::inspect(host, &**manager, server, None);
        let problem = info.problem.as_ref();
        return match problem.map(|p| p.get(crate::help_i18n::Lang::En)) {
            None => skip(out, INSTALLED),
            Some(p) => skip(
                out,
                &format!("{INSTALLED}, and not changed: {p} (`cosmea runner service install --server {server}`)"),
            ),
        };
    }
    let yes = match given.service {
        Some(yes) => yes,
        None => ask_for(ask, out, Question::Service, PROMPT, yes_no)?,
    };
    if !yes {
        return skip(out, NOT_INSTALLED);
    }
    step(out, "now", ID, "installing the service");
    let req = Request {
        server: server.to_string(),
        config: None,
        path_dirs: Vec::new(),
    };
    match service::install(host, &**manager, &req) {
        Ok(plan) => {
            for l in plan.lines() {
                line(out, &l);
            }
            step(
                out,
                "done",
                ID,
                "the runner starts now and at every login (`cosmea runner service status` shows it)",
            );
            Ok(true)
        }
        Err(why) => {
            step(out, "failed", ID, &why);
            Ok(false)
        }
    }
}

/// `--dry-run`: what the step would do, from the options and the files. It gets no manager.
pub(super) fn would(
    host: Result<&Host, &str>,
    server: Option<&str>,
    given: &Given,
    file: &Path,
    out: &mut dyn Write,
) -> Result<(), String> {
    // A file that `init` would write first is one the runner accepts.
    let nothing = if exists(file)? {
        nothing_to_start(file, server)?
    } else {
        (given.workers == Some(false)).then(|| NO_FILE.to_string())
    };
    let text = match (nothing, host) {
        (Some(why), _) => format!("skip this: {why}"),
        (None, Err(why)) => format!("skip this: {why}"),
        (None, Ok(host)) => match server {
            Some(s) if installed(host, s) => format!("skip this: {INSTALLED}"),
            _ => match given.service {
                Some(true) => "use: yes".into(),
                Some(false) => "use: no".into(),
                None => "ask whether to install the service".into(),
            },
        },
    };
    step(out, "would", ID, &text);
    Ok(())
}
