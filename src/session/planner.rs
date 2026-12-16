//! A slow, optional observer of the same frames already delivered to Skydive.
use std::{collections::VecDeque, sync::Mutex, time::Duration};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use tokio::{
    sync::{Notify, oneshot},
    time::{Instant, sleep_until, timeout},
};

use super::{Packet, Session, SessionEvent, marker_text};
use crate::{
    config::PlannerConfig,
    options::{Options, Transport},
    protocol,
};

mod codex;
use codex::{Action, Codex};

#[derive(Default, Serialize)]
struct Progress {
    succeeded: u64,
    failed: u64,
    label: String,
    reply: String,
}

#[derive(Default, Serialize)]
struct Task {
    goal: String,
    updates: VecDeque<String>,
    memory: String,
    last_instruction: String,
    progress: Progress,
}

#[derive(Default)]
struct State {
    task: Option<Task>,
    paused: bool,
    checking_safety: bool,
    requested: Option<oneshot::Sender<(u64, Vec<u8>)>>,
}

pub(super) struct Planner {
    config: PlannerConfig,
    model: Codex,
    state: Mutex<State>,
    changed: Notify,
}

pub(super) struct Sample {
    requested: oneshot::Sender<(u64, Vec<u8>)>,
    jpeg: Vec<u8>,
}

impl Sample {
    pub(super) fn deliver(self, epoch: u64) {
        let _ = self.requested.send((epoch, self.jpeg));
    }
}

impl Planner {
    pub(super) fn new(opts: &Options) -> Option<Self> {
        if !opts.planner_enabled() {
            return None;
        }
        let planner = Self {
            config: opts.planner_config(),
            model: Codex::default(),
            state: Mutex::default(),
            changed: Notify::new(),
        };
        if !opts.prompt().trim().is_empty() {
            planner.user_message(opts.prompt());
        }
        Some(planner)
    }

    pub(super) fn sample(&self, frame: &crate::frame::VideoFrame) -> Option<Sample> {
        let requested = self.state.lock().unwrap().requested.take()?;
        if requested.is_closed() {
            return None;
        }
        let jpeg = frame.clone().into_jpeg_bytes().ok()?.to_vec();
        Some(Sample { requested, jpeg })
    }

    pub(super) fn user_message(&self, text: &str) {
        let mut state = self.state.lock().unwrap();
        if !state.paused {
            if let Some(task) = &mut state.task {
                if task.updates.len() == 4 {
                    task.updates.pop_front();
                }
                task.updates.push_back(text.to_owned());
            } else {
                state.task = Some(Task {
                    goal: text.to_owned(),
                    ..Task::default()
                });
            }
        } else {
            // Never resume an old objective over a new, unobserved user request.
            state.task = None;
        }
        self.changed.notify_one();
    }

    pub(super) fn pause(&self, paused: bool) {
        self.state.lock().unwrap().paused = paused;
        self.changed.notify_one();
    }

    pub(super) fn safety_started(&self) {
        self.state.lock().unwrap().checking_safety = true;
        self.changed.notify_one();
    }

    pub(super) fn safety_finished(&self, blocked: bool) {
        let mut state = self.state.lock().unwrap();
        state.checking_safety = false;
        if blocked {
            state.task = None;
        }
        self.changed.notify_one();
    }

    fn progress(&self, update: impl FnOnce(&mut Progress)) {
        let mut state = self.state.lock().unwrap();
        if !state.paused
            && let Some(task) = &mut state.task
        {
            update(&mut task.progress);
        }
    }

    pub(super) fn label(&self, text: &str) {
        self.progress(|p| p.label = text.chars().take(256).collect());
    }

    pub(super) fn command(&self, succeeded: bool, reply: Option<&str>) {
        self.progress(|p| {
            if succeeded {
                p.succeeded += 1;
                if let Some(text) = reply {
                    p.reply = text.chars().take(512).collect();
                }
            } else {
                p.failed += 1;
            }
        });
    }

    async fn next_frame(&self) -> (u64, Vec<u8>) {
        loop {
            let (tx, rx) = oneshot::channel();
            self.state.lock().unwrap().requested = Some(tx);
            if let Ok(frame) = rx.await {
                return frame;
            }
            // The queued frame was dropped or superseded before transmission.
        }
    }

    pub(super) async fn run(&self, session: &Session<'_>) -> Result<()> {
        session.ready.subscribe().wait_for(|ready| *ready).await?;
        session.planner_log(&format!(
            "{} · reviewing typed goals every {}s · /planner pause or /planner resume",
            self.config.model, self.config.interval_seconds
        ));
        let mut next = Instant::now();
        loop {
            let active = {
                let state = self.state.lock().unwrap();
                state.task.is_some() && !state.paused && !state.checking_safety
            };
            tokio::select! {
                biased;
                _ = self.changed.notified() => {}
                result = self.review(session, &mut next), if active => {
                    if let Err(error) = result {
                        self.state.lock().unwrap().task = None;
                        session.planner_log(&format!("Review failed ({error}). Skydive continues without guidance."));
                    }
                }
            }
        }
    }

    async fn review(&self, session: &Session<'_>, next: &mut Instant) -> Result<()> {
        sleep_until(*next).await;
        let (epoch, jpeg) = self.next_frame().await;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }
        let context = {
            let mut state = self.state.lock().unwrap();
            let Some(task) = &mut state.task else {
                return Ok(());
            };
            let context = json!({
                "platform":session.opts.mode,
                "session_context":session.opts.context(),
                "strategy_notes":self.config.instructions,
                "elapsed_seconds":session.start.elapsed().as_secs(),
                "task":task
            });
            task.progress = Progress::default();
            context
        };
        *next = Instant::now() + Duration::from_secs(self.config.interval_seconds);
        let decision = timeout(
            Duration::from_secs(25),
            self.model.review(&self.config, &context, &jpeg),
        )
        .await
        .context("Planner timed out")??;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }

        if decision.action == Action::Done {
            self.state.lock().unwrap().task = None;
            session.planner_log("Finished reviewing this goal.");
            return Ok(());
        }
        let permit = {
            let mut state = self.state.lock().unwrap();
            let Some(task) = &mut state.task else {
                return Ok(());
            };
            task.memory = decision.memory;
            if decision.action == Action::Wait || decision.instruction == task.last_instruction {
                return Ok(());
            }
            // Leave a congested channel to user input and command results.
            let Ok(permit) = session.outgoing.try_reserve() else {
                return Ok(());
            };
            task.last_instruction.clone_from(&decision.instruction);
            permit
        };
        let text = format!("[Planner] {}", decision.instruction);
        session.send_event(permit, protocol::text_event(&text));
        session.planner_log(&decision.instruction);
        Ok(())
    }
}

impl Session<'_> {
    pub(crate) fn planner_client(&self) -> Option<protocol::PlannerClient> {
        self.planner.as_ref().map(|p| p.model.client.clone())
    }

    fn planner_log(&self, message: &str) {
        let message = format!("[PLANNER] {}", marker_text(message));
        self.notify(SessionEvent::Log(message.clone()));
        if self.opts.transport() == Transport::Chrome {
            let _ = self
                .outgoing
                .try_send(Packet::Json(json!({"kind":"log","message":message})));
        } else {
            super::log(self.trace, &message);
        }
    }

    pub(super) async fn submit_text(&self, text: &str) -> Result<()> {
        if let Some(planner) = &self.planner {
            match text {
                "/planner pause" | "/planner resume" => {
                    let pause = text == "/planner pause";
                    planner.pause(pause);
                    self.planner_log(if pause { "Paused." } else { "Resumed." });
                    return Ok(());
                }
                _ => planner.user_message(text),
            }
        }
        self.event(protocol::text_event(text)).await
    }
}

#[cfg(test)]
mod tests;
