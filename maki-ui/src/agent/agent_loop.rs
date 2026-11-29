use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use arc_swap::ArcSwap;
use futures_lite::future;
use maki_agent::agent::{self, AgentHooks};
use maki_agent::mcp::config::McpServerStatus;
use maki_agent::mcp::{McpHandle, McpSession};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::Resumed;
use maki_agent::template;
use maki_agent::template::Vars;
use maki_agent::tools::{
    FileAccess, RequestTools, ToolAudience, ToolRegistry, format_examples_as_text,
};
use maki_agent::{
    Agent, AgentConfig, AgentEvent, AgentInput, AgentParams, AgentRunParams, CancelMap,
    CancelToken, DoneReason, Envelope, EventSender, History, Instructions, McpCommand, PromptRole,
    RunContext, RunContextBuilder, RunLedger, SessionMailbox, SharedMessages, ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_lua::EventHandle;
use maki_providers::{
    AgentError, ContextGauge, Message, Model, StreamResponse, adapt_images_for_model, cache_guard,
    estimate_prompt_tokens,
};
use maki_storage::id::SessionRef;
use serde_json::Value;
use tracing::{error, warn};

use super::ModelSlot;
use super::keepwarm::{self, WarmOutcome, warm_messages};
use super::run_cancels::RunCancels;
use super::shared_queue::{self, QueueReceiver, QueueRun};
use crate::components::settings_picker::UserSettings;

fn base_tools(
    vars: &Vars,
    model: &Model,
    config: &AgentConfig,
    has_mcp: bool,
    workflow: bool,
) -> RequestTools {
    RequestTools::build(
        ToolRegistry::global(),
        vars,
        model,
        config,
        &[],
        workflow,
        has_mcp,
    )
}

/// `/tool_prompt` body: one `## name` section per tool the model is offered,
/// with its instruction text and examples, in request order. MCP tools are
/// already merged into `tools` by [`agent::request_tools`].
fn render_tool_prompt(tools: &Value) -> String {
    let defs = tools.as_array();
    let count = defs.map_or(0, |defs| defs.len());
    let mut out = format!("{count} tools enabled\n");
    for def in defs.into_iter().flatten() {
        let Some(name) = def["name"].as_str() else {
            continue;
        };
        out.push_str("\n## ");
        out.push_str(name);
        out.push_str("\n\n");
        match def["description"].as_str() {
            Some(desc) if !desc.trim().is_empty() => {
                out.push_str(desc);
                out.push('\n');
            }
            _ => out.push_str("(no description)\n"),
        }
        // Native `input_examples` ride outside the description, so surface
        // them here or supporting models would look example-less.
        if let Some(text) = format_examples_as_text(&def["input_examples"]) {
            out.push('\n');
            out.push_str(&text);
            out.push('\n');
        }
    }
    out
}

pub(super) struct AgentLoop {
    model_slot: Arc<ArcSwap<ModelSlot>>,
    config: AgentConfig,
    tool_output_lines: ToolOutputLines,
    vars: Vars,
    instructions: Instructions,
    mcp: Option<McpSession>,
    history: History,
    /// Owned beside `history` because it describes that transcript and outlives
    /// every run over it, so the provider's own counts pile up between turns.
    gauge: ContextGauge,
    btw_system: Arc<ArcSwap<String>>,
    btw_tools: Arc<ArcSwap<String>>,
    prompt_meta: Arc<ArcSwap<super::PromptMeta>>,
    prompt_dirty: Arc<AtomicBool>,
    cancels: Arc<RunCancels>,
    permissions: Arc<PermissionManager>,
    file_access: Arc<FileAccess>,
    agent_tx: flume::Sender<Envelope>,
    answer_rx: Arc<async_lock::Mutex<flume::Receiver<String>>>,
    queue: Arc<QueueReceiver>,
    session_id: SessionRef,
    mailbox: SessionMailbox,
    timeouts: maki_providers::Timeouts,
    lua_handle: EventHandle,
    subagent_cancels: Arc<CancelMap<String>>,
    model_policy: Arc<ModelPolicy>,
    warm_request: Option<agent::WarmRequest>,
}

impl AgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        model_slot: Arc<ArcSwap<ModelSlot>>,
        config: AgentConfig,
        tool_output_lines: ToolOutputLines,
        resumed: Resumed,
        shared_history: SharedMessages,
        btw_system: Arc<ArcSwap<String>>,
        btw_tools: Arc<ArcSwap<String>>,
        prompt_meta: Arc<ArcSwap<super::PromptMeta>>,
        prompt_dirty: Arc<AtomicBool>,
        mcp_handle: Option<McpHandle>,
        permissions: Arc<PermissionManager>,
        agent_tx: flume::Sender<Envelope>,
        answer_rx: flume::Receiver<String>,
        queue: Arc<QueueReceiver>,
        cancels: Arc<RunCancels>,
        mailbox: SessionMailbox,
        timeouts: maki_providers::Timeouts,
        lua_handle: EventHandle,
        subagent_cancels: Arc<CancelMap<String>>,
        model_policy: Arc<ModelPolicy>,
    ) -> Self {
        let mcp = mcp_handle.map(|h| McpSession::new(h, &resumed.history));
        Self {
            session_id: resumed.id,
            model_slot,
            config,
            tool_output_lines,
            vars: Vars::default(),
            instructions: Instructions::default(),
            mcp,
            history: History::restored(resumed.history).with_mirror(shared_history),
            gauge: ContextGauge::restored(resumed.context_size),
            btw_system,
            btw_tools,
            prompt_meta,
            prompt_dirty,
            cancels,
            permissions,
            file_access: FileAccess::fresh(),
            agent_tx,
            answer_rx: Arc::new(async_lock::Mutex::new(answer_rx)),
            queue,
            mailbox,
            timeouts,
            lua_handle,
            subagent_cancels,
            model_policy,
            warm_request: None,
        }
    }

    pub(super) async fn run(mut self) {
        if !self.initialize().await {
            return;
        }

        // Armed only by a completed run or a ping: at startup there is no warm
        // cache to protect, and the first real turn pays the cache write
        // either way.
        let mut next_warm: Option<Instant> = None;
        let mut warm_pings: u32 = 0;
        // Consecutive misses: the first one usually means the TTL already
        // lapsed (a retry storm kept the loop busy past it), and the next ping
        // rewrites the cache, so one miss keeps pinging. Only a run clears it.
        let mut warm_misses: u32 = 0;
        // Set when the stretch stood down: a prompt arrived mid-ping, the
        // prompt is too small, or misses look structural.
        let mut warm_stop = false;
        loop {
            enum Wake {
                Queue(Result<(), flume::RecvError>),
                Warm,
            }
            let woke = future::race(
                async { Wake::Queue(self.queue.recv_notify().await) },
                async {
                    match next_warm {
                        Some(at) => {
                            smol::Timer::at(at).await;
                        }
                        None => std::future::pending().await,
                    }
                    Wake::Warm
                },
            )
            .await;
            match woke {
                Wake::Queue(Err(_)) => return,
                Wake::Queue(Ok(())) => {}
                Wake::Warm => {
                    let mut failed_at = None;
                    match self.keep_warm(warm_pings + 1).await {
                        WarmOutcome::Sent(cache_read) => {
                            warm_pings += 1;
                            warm_misses = if cache_read == 0 { warm_misses + 1 } else { 0 };
                        }
                        WarmOutcome::Failed => {
                            warm_pings += 1;
                            failed_at = Some(Instant::now());
                        }
                        WarmOutcome::StandDown => warm_stop = true,
                    }
                    warm_stop = warm_stop || warm_misses >= keepwarm::WARM_MAX_MISSES;
                    next_warm = self.warm_deadline(warm_pings, warm_stop, failed_at);
                    if next_warm.is_none() && !warm_stop {
                        warn!(
                            pings = warm_pings,
                            max = keepwarm::WARM_MAX_PINGS,
                            "cache keep-alive standing down until the next run"
                        );
                    }
                }
            }

            // An out-of-band change (an edited prompt override file) asks for
            // a republish even with nothing queued to run.
            if self.prompt_dirty.swap(false, Ordering::Relaxed) {
                let slots = self.lua_handle.collect_prompt_slots_async().await;
                self.publish_btw_prompts(&slots);
            }
            let prev_api_at = self.warm_request.as_ref().map(|req| req.received_at);
            let mut last_run_id = None;
            while let Some(mut run) = self.queue.pop_run() {
                let Some(run_id) = run.drop_cancelled(self.cancels.min_run_id()) else {
                    continue;
                };
                last_run_id = Some(run_id);
                self.process_run(run, run_id).await;
            }
            if let Some(run_id) = last_run_id {
                let cur_api_at = self.warm_request.as_ref().map(|req| req.received_at);
                if cur_api_at.is_some() && cur_api_at != prev_api_at {
                    // Only a real turn that received a fresh API response resets
                    // the ping budget; side runs (`/rename`, `/checkpoint`) or
                    // cancelled turns leave the last API anchor intact.
                    warm_pings = 0;
                    warm_misses = 0;
                    warm_stop = false;
                }
                next_warm = self.warm_deadline(warm_pings, warm_stop, None);
                let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
                self.queue
                    .publish_if_empty(|| event_tx.try_send(AgentEvent::QueueDrained));
            }
        }
    }

    /// Arms the next ping anchored to `warm_request.received_at` (when the
    /// last API response landed) while keep-warm is on, a prior turn warmed
    /// this model, the model is eligible, the cache is not already stale, the
    /// `WARM_MAX_PINGS` budget lasts, and nothing stood the stretch down.
    fn warm_deadline(&self, pings: u32, stop: bool, failed_at: Option<Instant>) -> Option<Instant> {
        let slot = self.model_slot.load();
        let req = self
            .warm_request
            .as_ref()
            .filter(|req| req.model_spec == slot.model.spec())?;
        let enabled = UserSettings::load().keep_cache_warm;
        if !keepwarm::warm_scheduled(enabled, &slot.model, pings, stop) {
            return None;
        }
        keepwarm::next_deadline(req.received_at, Instant::now(), failed_at)
    }

    /// Replays the current conversation as a tiny side request so the
    /// provider's prompt cache outlives its TTL. Response and usage are
    /// discarded: nothing lands in history, ledger, or turn stats. A prompt
    /// arriving mid-ping aborts it, and dropping a read-only request loses
    /// nothing.
    async fn keep_warm(&mut self, ping: u32) -> WarmOutcome {
        if !UserSettings::load().keep_cache_warm {
            return WarmOutcome::StandDown;
        }
        let slot = self.model_slot.load();
        if !keepwarm::model_eligible(&slot.model) {
            return WarmOutcome::StandDown;
        }
        let Some(req) = self.warm_request.as_ref() else {
            return WarmOutcome::StandDown;
        };
        if req.received_at.elapsed() >= keepwarm::WARM_STALE_AFTER {
            warn!(
                elapsed_secs = req.received_at.elapsed().as_secs(),
                "cache keep-alive stood down: last API response already past TTL"
            );
            return WarmOutcome::StandDown;
        }
        if req.model_spec != slot.model.spec() {
            let reason = format!(
                "model changed ({} -> {})",
                req.model_spec,
                slot.model.spec()
            );
            EventSender::new(self.agent_tx.clone(), crate::app::RESTORE_RUN_ID).try_send(
                AgentEvent::CacheKeptWarm {
                    cache_read: 0,
                    ping,
                    drift_reason: Some(reason),
                },
            );
            return WarmOutcome::StandDown;
        }
        let snapshot = warm_messages(self.history.as_slice());
        let prompt_tokens = estimate_prompt_tokens(&snapshot, &req.system, &req.tools);
        if !keepwarm::warm_due(prompt_tokens) {
            warn!(
                prompt_tokens,
                "cache keep-alive stood down: prompt too small to keep warm"
            );
            return WarmOutcome::StandDown;
        }

        let opts = req.opts.clamped(&slot.model);
        let budget = agent::planned_output(
            &slot.model,
            opts,
            self.config.max_turn_output,
            prompt_tokens.max(self.gauge.size()),
        );
        let fitted = slot.model.with_turn_output(budget);

        let _verify = cache_guard::verify_only(self.session_id.as_str());
        let (event_tx, event_rx) = flume::unbounded();
        let ping_request = async {
            let adapted = adapt_images_for_model(&fitted, &snapshot).await;
            slot.provider
                .stream_message(
                    &fitted,
                    &adapted,
                    &req.system,
                    &req.tools,
                    &event_tx,
                    opts,
                    Some(&self.session_id),
                )
                .await
        };
        enum PingRace {
            Ping(Result<StreamResponse, AgentError>),
            Prompt,
        }
        let outcome = future::race(async { PingRace::Ping(ping_request.await) }, async {
            let _ = self.queue.recv_notify().await;
            PingRace::Prompt
        })
        .await;
        // Held so provider sends into the channel never fail mid-request;
        // dropped with the scope.
        let _events = event_rx;
        match outcome {
            PingRace::Ping(Ok(response)) => {
                if let Some(req) = &mut self.warm_request {
                    req.received_at = Instant::now();
                }
                warn!(
                    model = %slot.model.id,
                    cache_read = response.usage.cache_read,
                    ping,
                    "cache keep-alive sent"
                );
                EventSender::new(self.agent_tx.clone(), crate::app::RESTORE_RUN_ID).try_send(
                    AgentEvent::CacheKeptWarm {
                        cache_read: response.usage.cache_read,
                        ping,
                        drift_reason: None,
                    },
                );
                if response.usage.cache_read == 0 {
                    warn!(
                        model = %slot.model.id,
                        "cache keep-alive missed; the next ping rebuilds the cache"
                    );
                }
                WarmOutcome::Sent(response.usage.cache_read)
            }
            PingRace::Ping(Err(AgentError::CacheDrift { reason })) => {
                warn!(
                    model = %slot.model.id,
                    reason = %reason,
                    ping,
                    "cache keep-alive aborted: outbound cache drift detected"
                );
                EventSender::new(self.agent_tx.clone(), crate::app::RESTORE_RUN_ID).try_send(
                    AgentEvent::CacheKeptWarm {
                        cache_read: 0,
                        ping,
                        drift_reason: Some(reason),
                    },
                );
                WarmOutcome::StandDown
            }
            PingRace::Ping(Err(e)) => {
                warn!(error = %e, model = %slot.model.id, ping, "cache keep-alive failed");
                WarmOutcome::Failed
            }
            PingRace::Prompt => {
                warn!("cache keep-alive aborted: a prompt arrived first");
                WarmOutcome::StandDown
            }
        }
    }

    async fn process_run(&mut self, run: QueueRun, run_id: u64) {
        let live = self.cancels.start(run_id);
        let result = self.dispatch_run(run, run_id, live.token()).await;
        // A `tool_use_id` only names work inside the run that issued the call,
        // so the run ending is what stops whatever still hangs off one, rather
        // than a group emptying out.
        self.subagent_cancels.cancel_all();

        // A cancel arrives here as `Ok`, since esc is what the user asked for.
        // As an error it would draw a second "Cancelled." bubble under the one
        // the app already drew, leave the status bar red and fail the exit
        // under `--exit-on-done`.
        if let Err(e) = result {
            self.emit_error(run_id, e);
        }
    }

    async fn dispatch_run(
        &mut self,
        run: QueueRun,
        run_id: u64,
        cancel: &CancelToken,
    ) -> Result<(), AgentError> {
        let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
        match run {
            QueueRun::Compact(compaction) => {
                self.do_compact(&event_tx, compaction.instructions.as_deref(), cancel)
                    .await?;
            }
            QueueRun::Checkpoint { .. } => self.do_checkpoint(&event_tx).await?,
            QueueRun::Rename { messages, .. } => self.do_rename(&event_tx, messages).await?,
            QueueRun::Messages(messages) => {
                let inputs = messages
                    .into_iter()
                    .map(|queued| {
                        if !queued.displayed {
                            let _ = event_tx.send(AgentEvent::QueueItemConsumed {
                                text: queued.text,
                                images: queued.input.images.clone(),
                            });
                        }
                        queued.input
                    })
                    .collect();
                if let Some(input) = shared_queue::merge_inputs(inputs) {
                    self.do_agent_run(input, event_tx, cancel).await?;
                }
            }
        }
        Ok(())
    }

    /// Startup belongs to the loop, not to any run, so it watches teardown. Esc
    /// only means the user gave up on a prompt, and ending the loop over that
    /// would leave the session on screen with nothing to serve it.
    async fn initialize(&mut self) -> bool {
        let teardown = self.cancels.teardown().clone();
        self.vars = template::env_vars();
        self.reload_instructions().await;
        if teardown.is_cancelled() {
            return false;
        }
        // First point the prompt is fully resolved: instructions are on disk
        // and the plugin host is up, so the slots are real rather than empty.
        let slots = self.lua_handle.collect_prompt_slots_async().await;
        self.publish_btw_prompts(&slots);

        if let Some(ref mcp) = self.mcp {
            // The queue is drained right after this, and a prompt typed during
            // startup must still carry the MCP tools.
            if teardown.race(mcp.ready()).await.is_err() {
                return false;
            }
            spawn_oauth_for_needs_auth(mcp);
            // The earlier publish could not know the MCP tools or the servers'
            // instructions yet; `/tool_prompt` and `/system_prompt` show both.
            let slots = self.lua_handle.collect_prompt_slots_async().await;
            self.publish_btw_prompts(&slots);
        }
        !teardown.is_cancelled()
    }

    async fn do_compact(
        &mut self,
        event_tx: &EventSender,
        instructions: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<DoneReason, AgentError> {
        let slot = self.model_slot.load();
        let (provider, model) = agent::resolve_compaction_model(
            &slot.provider,
            &slot.model,
            self.timeouts,
            &self.model_policy,
        );
        // Compaction resizes the gauge, and the gauge has to describe the whole
        // next prompt. A standalone `/compact` has no mode of its own, so this
        // is the same Build-mode prompt `publish_btw_system` builds from the
        // vars, instructions and slots a run would use.
        let system = self.system_prompt(&self.lua_handle.collect_prompt_slots_async().await);
        let base = base_tools(&self.vars, &model, &self.config, self.mcp.is_some(), false);
        let tools = agent::request_tools(&base, self.mcp.as_ref());
        let hooks = AgentHooks {
            registry: ToolRegistry::global(),
            session_id: Some(&self.session_id),
            task_id: None,
            model: &slot.model,
            cancel,
            context_size: self.gauge.size(),
        };
        let result = agent::compact(
            &*provider,
            &model,
            &mut self.history,
            &mut self.gauge,
            &system,
            &tools,
            event_tx,
            None,
            &hooks,
            &self.config,
            instructions,
            self.timeouts.retry,
        )
        .await;
        if result.is_ok() {
            self.warm_request = None;
            cache_guard::clear(self.session_id.as_str());
        }
        result
    }

    /// `/checkpoint`: a re-anchoring summary without compaction's history
    /// rewrite, so the transcript the user sees is never touched.
    async fn do_checkpoint(&mut self, event_tx: &EventSender) -> Result<(), AgentError> {
        let slot = self.model_slot.load();
        let (provider, model) = agent::resolve_compaction_model(
            &slot.provider,
            &slot.model,
            self.timeouts,
            &self.model_policy,
        );
        agent::checkpoint(&*provider, &model, &mut self.history, event_tx, None).await
    }

    /// `/rename`: the model names the session, and the title rides back on
    /// `AgentEvent::RenameResult` for the app to apply.
    async fn do_rename(
        &mut self,
        event_tx: &EventSender,
        messages: Vec<Message>,
    ) -> Result<(), AgentError> {
        let slot = self.model_slot.load();
        let model = slot.model.clone();
        let provider = Arc::clone(&slot.provider);
        drop(slot);
        agent::rename_session(&*provider, &model, &messages, event_tx).await
    }

    async fn do_agent_run(
        &mut self,
        mut input: AgentInput,
        event_tx: EventSender,
        cancel: &CancelToken,
    ) -> Result<DoneReason, AgentError> {
        let old_cwd = self.vars.apply("{cwd}").into_owned();
        self.vars = template::env_vars();
        if *self.vars.apply("{cwd}") != old_cwd {
            self.reload_instructions().await;
        }

        if let Some(ref prompt_ref) = input.prompt {
            let Some(ref mcp) = self.mcp else {
                return Err(AgentError::Tool {
                    tool: "mcp_prompt".into(),
                    message: "MCP not available".into(),
                });
            };
            let messages = mcp
                .get_prompt(&prompt_ref.qualified_name, &prompt_ref.arguments)
                .await
                .map_err(|e| AgentError::Tool {
                    tool: "mcp_prompt".into(),
                    message: e.to_string(),
                })?;
            for pm in messages {
                let text = pm.content.text.unwrap_or_default();
                let msg = match pm.role {
                    PromptRole::Assistant => Message {
                        role: maki_providers::Role::Assistant,
                        content: vec![maki_providers::ContentBlock::Text { text }],
                        ..Default::default()
                    },
                    PromptRole::User => Message::user(text),
                };
                input.preamble.push(msg);
            }
        }

        let prompt_slots = Arc::new(self.lua_handle.collect_prompt_slots_async().await);
        let vars = self.vars.clone();
        let instructions = self.instructions.text.clone();
        let slots = Arc::clone(&prompt_slots);
        let config = self.config.clone();
        let has_mcp = self.mcp.is_some();
        let run_builder: RunContextBuilder = Arc::new(move |model, mode, workflow| RunContext {
            system: agent::build_system_prompt(&vars, mode, &instructions, &slots, model),
            tools: base_tools(&vars, model, &config, has_mcp, workflow),
        });
        // Read after the awaits above, not before: a switch can land while the
        // run is still starting up, and prompt, tools and request all have to
        // name the model that is current now.
        let slot = self.model_slot.load();
        let RunContext { system, tools } = run_builder(&slot.model, &input.mode, input.workflow);
        self.publish_btw_prompts(&prompt_slots);

        while self.answer_rx.lock().await.try_recv().is_ok() {}

        let mut agent = Agent::new(
            AgentParams {
                provider: Arc::clone(&slot.provider),
                model: slot.model.clone(),
                config: self.config.clone(),
                tool_output_lines: self.tool_output_lines,
                permissions: Arc::clone(&self.permissions),
                session_id: Some(self.session_id.clone()),
                task_id: None,
                mailbox: Some(self.mailbox.clone()),
                timeouts: self.timeouts,
                file_access: Arc::clone(&self.file_access),
                prompt_slots: Arc::clone(&prompt_slots),
                subagent_cancels: Arc::clone(&self.subagent_cancels),
                ledger: Arc::new(RunLedger::default()),
                registry: Arc::clone(maki_agent::tools::ToolRegistry::global_arc()),
                audience: ToolAudience::MAIN,
                model_policy: Arc::clone(&self.model_policy),
            },
            AgentRunParams {
                history: &mut self.history,
                gauge: &mut self.gauge,
                system,
                event_tx,
                tools,
            },
        )
        .with_loaded_instructions(self.instructions.loaded.clone())
        .with_user_response_rx(Arc::clone(&self.answer_rx))
        .with_interrupt_source(Arc::clone(&self.queue) as Arc<dyn maki_agent::InterruptSource>)
        .with_cancel(cancel.clone())
        .with_model_sync(Arc::clone(&self.model_slot), run_builder)
        .with_mcp(self.mcp.clone());

        let result = agent.run(input).await;
        if let Some(req) = agent.take_last_request() {
            self.warm_request = Some(req);
        }
        drop(agent);
        result
    }

    async fn reload_instructions(&mut self) {
        let cwd = self.vars.apply("{cwd}").into_owned();
        self.instructions = smol::unblock(move || agent::load_instructions(&cwd)).await;
    }

    fn publish_btw_prompts(&self, prompt_slots: &maki_agent::prompt::ResolvedSlots) {
        self.btw_system
            .store(Arc::new(self.system_prompt(prompt_slots)));
        self.publish_btw_tools();
        self.prompt_meta.store(Arc::new(super::PromptMeta {
            instruction_files: self.instructions.loaded.paths(),
            after_sources: prompt_slots
                .get(
                    maki_agent::prompt::PromptId::System,
                    maki_agent::prompt::Slot::AfterInstructions,
                )
                .iter()
                .map(|e| e.plugin.to_string())
                .collect(),
        }));
    }

    fn publish_btw_tools(&self) {
        self.btw_tools.store(Arc::new(self.tool_prompt()));
    }

    /// Always pins `Build` mode and no workflow: btw runs neither, so Plan-mode
    /// constraints would only confuse the model and a gauge sizing this only
    /// cares about the length. Everything else matches the live prompt,
    /// connected MCP servers' instructions included.
    fn system_prompt(&self, prompt_slots: &maki_agent::prompt::ResolvedSlots) -> String {
        let system = agent::build_system_prompt(
            &self.vars,
            &maki_agent::AgentMode::Build,
            &self.instructions.text,
            prompt_slots,
            &self.model_slot.load().model,
        );
        agent::request_system(&system, self.mcp.as_ref()).into_owned()
    }

    /// What `/tool_prompt` shows: every tool definition a run would send, with
    /// MCP tools merged in, rendered as `## name` + instruction text. Pins
    /// `workflow = false` for the same reason [`Self::system_prompt`] pins
    /// `Build` mode.
    fn tool_prompt(&self) -> String {
        let model = self.model_slot.load().model.clone();
        let base = base_tools(&self.vars, &model, &self.config, self.mcp.is_some(), false);
        render_tool_prompt(&agent::request_tools(&base, self.mcp.as_ref()))
    }

    fn emit_error(&self, run_id: u64, error: AgentError) {
        error!(error = %error, "agent error");
        let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
        let _ = event_tx.send(AgentEvent::Error {
            message: error.user_message(),
        });
    }
}

fn spawn_oauth_for_needs_auth(handle: &McpHandle) {
    let snapshot = handle.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = handle.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        smol::spawn(async move {
            let storage = match maki_storage::StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = maki_agent::mcp::oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                maki_agent::mcp::oauth::Interaction::Background,
                oauth,
                ca_file.as_deref(),
            )
            .await
            {
                tracing::warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            tracing::info!(server = %server_name, "MCP server authenticated via OAuth");
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use test_case::test_case;

    const ALPHA: &str = "alpha";
    const BETA: &str = "beta";
    const ALPHA_INSTR: &str = "Alpha does things.";
    const BETA_INSTR: &str = "Beta does other things.";

    #[test]
    fn renders_one_section_per_tool_in_order() {
        let tools = json!([
            {"name": ALPHA, "description": ALPHA_INSTR},
            {"name": BETA, "description": BETA_INSTR},
        ]);
        let out = render_tool_prompt(&tools);
        let alpha_at = out.find(&format!("## {ALPHA}")).expect("alpha section");
        let beta_at = out.find(&format!("## {BETA}")).expect("beta section");
        assert!(alpha_at < beta_at, "request order must be kept:\n{out}");
        assert!(out.starts_with("2 tools enabled"), "{out}");
        assert!(
            out.contains(ALPHA_INSTR) && out.contains(BETA_INSTR),
            "{out}"
        );
    }

    #[test_case(Some(""), "no description" ; "blank_description")]
    #[test_case(None, "no description" ; "missing_description")]
    fn nameless_description_falls_back_to_placeholder(description: Option<&str>, needle: &str) {
        let mut def = json!({"name": ALPHA});
        if let Some(desc) = description {
            def["description"] = json!(desc);
        }
        let out = render_tool_prompt(&json!([def]));
        assert!(out.contains(needle), "{out}");
    }

    #[test]
    fn native_input_examples_render_after_description() {
        let def = json!({
            "name": ALPHA,
            "description": ALPHA_INSTR,
            "input_examples": [{"code": "print('hi')"}],
        });
        let out = render_tool_prompt(&json!([def]));
        let desc_at = out.find(ALPHA_INSTR).expect("description");
        let examples_at = out.find("Examples:").expect("examples section");
        assert!(desc_at < examples_at, "{out}");
        assert!(out.contains("print('hi')"), "{out}");
    }

    #[test]
    fn empty_tool_list_renders_zero_header() {
        let out = render_tool_prompt(&json!([]));
        assert_eq!(out, "0 tools enabled\n");
    }
}
