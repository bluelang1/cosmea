//! An in-process product for tests: it records how it was started and what it was told, and
//! answers each message as its [`Script`] says. Its environment is computed exactly as
//! Claude Code's ([`super::claude::child_env`] over the runner's real environment), so a test
//! can assert what a real child would have received.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use super::{Event, Meter, Product, StartSpec, Usage, Worker};

pub type Hook =
    Arc<dyn Fn(StartSpec, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A finished turn as the fake reports it: every token on `model`.
fn done(
    ok: bool,
    text: &str,
    usage: Usage,
    model: &str,
    limited: Option<super::Limit>,
    denied: Vec<super::Denial>,
) -> Event {
    let mut meter = Meter::default();
    meter.add_usage(model, &usage);
    meter.requests = 1;
    Event::TurnDone {
        ok,
        text: text.into(),
        usage,
        model: Some(model.into()),
        meter,
        cumulative: Meter::default(),
        denied,
        limited,
    }
}

#[derive(Clone)]
pub enum Script {
    /// Run `hook` (it can call the worker's MCP socket), then finish the turn.
    Succeed { usage: Usage, hook: Option<Hook> },
    /// Exit with `code` after the first message, without a result.
    Crash { code: i32 },
    /// Never answer.
    Hang,
    /// End the turn with an error result.
    FailTurn,
    /// Report unreadable output.
    BrokenOutput,
    /// Wait `delay_ms`, then end the turn with the product's usage limit (reset in `resets_in`
    /// seconds, when given).
    UsageLimit {
        resets_in: Option<i64>,
        delay_ms: u64,
    },
    /// Wait `ms`, then succeed (for tasks that overlap in time).
    Slow { ms: u64 },
    /// Panic while the runner starts the worker (a bug inside the runner's run).
    Panic,
    /// Stage M3l: run `hook`, finish the turn, then exit with `code` (None: by a signal)
    /// although the input is still open (a program that ends while parked).
    SucceedThenExit {
        hook: Option<Hook>,
        code: Option<i32>,
    },
    /// Stage M2e: report each step's tokens as the turn's running total (one model call each,
    /// `step_ms` apart), then finish the turn (`finish`) or go silent.
    Spend {
        steps: Vec<Usage>,
        step_ms: u64,
        finish: bool,
    },
}

/// What a started fake saw.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub cwd: std::path::PathBuf,
    pub env: Vec<(String, String)>,
    pub messages: Vec<String>,
    pub killed: bool,
    /// The settings file's contents when the worker started.
    pub settings: Option<String>,
    /// Stage M4l C-R4: started as a security review worker.
    pub review: bool,
    /// Stage M4l C-R4: a review worker's command line as Claude Code would get it
    /// ([`super::claude::ClaudeCode::review_args`] for this start).
    pub args: Vec<String>,
    /// Stage M4l C-R4: a review worker's MCP configuration file's contents.
    pub mcp: Option<String>,
}

#[derive(Clone)]
pub struct Fake {
    pub script: Script,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    /// What every finished turn reports as refused by the program itself.
    pub denials: Vec<super::Denial>,
    /// The product name (`claude` unless [`Fake::named`]).
    pub name: String,
    /// The model it says it runs (its setting and every reported turn).
    pub model: String,
}

impl Fake {
    pub fn new(script: Script) -> Fake {
        Fake {
            script,
            seen: Arc::new(Mutex::new(Vec::new())),
            denials: Vec::new(),
            name: "claude".into(),
            model: "fake-model".into(),
        }
    }

    /// A fake of another product (a second pool, stage M2d).
    pub fn named(script: Script, name: &str) -> Fake {
        Fake {
            name: name.into(),
            ..Fake::new(script)
        }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Product for Fake {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    fn check(&self) -> Result<String, String> {
        Ok("0.0.0-fake".into())
    }

    /// The same file Claude Code gets, so tests can check what was written and removed.
    fn settings(
        &self,
        profile: &crate::runner::profile::Profile,
        hook: &[String],
    ) -> Option<(String, String)> {
        Some((
            super::claude::SETTINGS_FILE.into(),
            serde_json::to_string_pretty(&super::claude::render_settings(profile, hook))
                .unwrap_or_default(),
        ))
    }

    fn start(&self, spec: StartSpec) -> Result<Worker, String> {
        self.start_as(spec, false)
    }

    /// Stage M4l C-R4: the same scripted worker, recorded as a review with the command line
    /// and environment Claude Code's review start would use.
    fn start_review(&self, spec: StartSpec) -> Result<Worker, String> {
        if spec.settings_file.is_none() {
            return Err("no settings file for the review worker".into());
        }
        self.start_as(spec, true)
    }
}

impl Fake {
    fn start_as(&self, spec: StartSpec, review: bool) -> Result<Worker, String> {
        if matches!(self.script, Script::Panic) {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Seen {
                    cwd: spec.cwd.clone(),
                    ..Seen::default()
                });
            panic!("the fake product panics as asked");
        }
        let idx = {
            let mut s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            s.push(Seen {
                cwd: spec.cwd.clone(),
                env: super::claude::child_env(std::env::vars(), &spec.env),
                settings: spec
                    .settings_file
                    .as_ref()
                    .and_then(|f| std::fs::read_to_string(f).ok()),
                review,
                args: if review {
                    super::claude::ClaudeCode::new(None, None).review_args(&spec)
                } else {
                    Vec::new()
                },
                mcp: review
                    .then(|| std::fs::read_to_string(&spec.mcp_config).ok())
                    .flatten(),
                ..Seen::default()
            });
            s.len() - 1
        };
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
        let seen = self.seen.clone();
        let script = self.script.clone();
        let denials = self.denials.clone();
        let model = self.model.clone();
        let ev = ev_tx.clone();
        tokio::spawn(async move {
            while let Some(m) = in_rx.recv().await {
                seen.lock().unwrap_or_else(|e| e.into_inner())[idx]
                    .messages
                    .push(m.clone());
                match &script {
                    Script::Succeed { usage, hook } => {
                        if let Some(h) = hook {
                            h(spec.clone(), m).await;
                        }
                        let _ = ev.send(done(
                            true,
                            "fake work done",
                            *usage,
                            &model,
                            None,
                            denials.clone(),
                        ));
                    }
                    Script::FailTurn => {
                        let one = Usage {
                            input: 1,
                            output: 1,
                            cache_read: 0,
                            cache_write: 0,
                        };
                        let _ = ev.send(done(
                            false,
                            "failed at /home/u/secret/path",
                            one,
                            &model,
                            None,
                            vec![],
                        ));
                    }
                    Script::UsageLimit {
                        resets_in,
                        delay_ms,
                    } => {
                        tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let limit = super::Limit {
                            resets_at: resets_in.map(|s| now + s),
                        };
                        let _ = ev.send(done(
                            false,
                            "usage limit reached",
                            Usage::default(),
                            &model,
                            Some(limit),
                            vec![],
                        ));
                    }
                    Script::Slow { ms } => {
                        tokio::time::sleep(std::time::Duration::from_millis(*ms)).await;
                        let _ = ev.send(done(
                            true,
                            "fake work done",
                            Usage::default(),
                            &model,
                            None,
                            vec![],
                        ));
                    }
                    Script::BrokenOutput => {
                        let _ =
                            ev.send(Event::Error("a line longer than 8 bytes at /home/u".into()));
                    }
                    Script::Crash { code } => {
                        let _ = ev.send(Event::Exited {
                            code: Some(*code),
                            detail: "fake crash".into(),
                        });
                        return;
                    }
                    Script::Spend {
                        steps,
                        step_ms,
                        finish,
                    } => {
                        let mut turn = Meter::default();
                        for u in steps {
                            tokio::time::sleep(std::time::Duration::from_millis(*step_ms)).await;
                            turn.add_usage(&model, u);
                            turn.requests += 1;
                            let _ = ev.send(Event::Progress(Some(turn.clone())));
                        }
                        if *finish {
                            let _ = ev.send(done(
                                true,
                                "fake work done",
                                turn.sum(),
                                &model,
                                None,
                                vec![],
                            ));
                        }
                    }
                    Script::SucceedThenExit { hook, code } => {
                        if let Some(h) = hook {
                            h(spec.clone(), m).await;
                        }
                        let _ = ev.send(done(
                            true,
                            "fake work done",
                            Usage::default(),
                            &model,
                            None,
                            vec![],
                        ));
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        let _ = ev.send(Event::Exited {
                            code: *code,
                            detail: "fake exit".into(),
                        });
                        return;
                    }
                    Script::Hang | Script::Panic => {}
                }
            }
            // Input closed: a normal end.
            let _ = ev.send(Event::Exited {
                code: Some(0),
                detail: String::new(),
            });
        });
        let seen = self.seen.clone();
        let killer = Box::new(move || {
            let mut s = seen.lock().unwrap_or_else(|e| e.into_inner());
            if !s[idx].killed {
                s[idx].killed = true;
                let _ = ev_tx.send(Event::Exited {
                    code: None,
                    detail: "killed".into(),
                });
            }
        });
        Ok(Worker::new(in_tx, ev_rx, killer, None))
    }
}
