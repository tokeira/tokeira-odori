//! The `Runner`: start runs, follow conversations, fetch typed results.
//!
//! The runner is pure client surface — it starts [`crate::run::AgentRun`]
//! workflow executions and interprets their results. The durable side (the
//! worker executing them) is registered separately via [`register_odori`]
//! and hosted by `odori-engine`'s bootstrap; a runner works identically
//! against the in-process embedded engine or a remote endpoint, because
//! both are just the Temporal contract.

use std::fmt;

use temporalio_client::{
    Client, WorkflowGetResultOptions, WorkflowIdConflictPolicy, WorkflowQueryOptions,
    WorkflowSignalOptions, WorkflowStartOptions, errors::WorkflowGetResultError,
};
use temporalio_common::error::IncomingError;
use temporalio_sdk::WorkerOptionsBuilder;
use thiserror::Error;

use crate::{
    output::{AgentOutput, OutputParseError},
    run::{
        AgentRun, RunConfig, RunEnd, RunInput, RunOutput, RunUsage, TurnActivities, TurnFailure,
        TurnRecord,
    },
    telemetry,
};

/// Run a client future inside the conversation's run span, when one is
/// held (reattached conversations have none).
async fn scoped<T>(
    telemetry: &Option<telemetry::ClientRunTelemetry>,
    future: impl Future<Output = T>,
) -> T {
    match telemetry {
        Some(telemetry) => telemetry.scope(future).await,
        None => future.await,
    }
}

/// Register Odori's workflow and activities on a worker under assembly.
///
/// `activities` carries the worker-side state (agent registry, providers);
/// the same registry is injected into every [`AgentRun`] instance through
/// the workflow factory (see `crate::run`'s determinism note).
pub fn register_odori(
    options: WorkerOptionsBuilder,
    activities: TurnActivities,
    tool_activities: crate::run::ToolActivities,
) -> Result<WorkerOptionsBuilder, temporalio_sdk::WorkflowRegistrationError> {
    let registry = activities.registry_handle();
    Ok(options
        .register_workflow_with_factory::<AgentRun, _>(move || {
            AgentRun::with_registry(registry.clone())
        })?
        .register_activities(activities)
        .register_activities(tool_activities))
}

/// Starts and follows agent runs against a connected client.
#[derive(Clone)]
pub struct Runner {
    client: Client,
    task_queue: String,
}

impl fmt::Debug for Runner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runner")
            .field("task_queue", &self.task_queue)
            .finish_non_exhaustive()
    }
}

impl Runner {
    /// A runner submitting to `task_queue` through `client`.
    pub fn new(client: Client, task_queue: impl Into<String>) -> Self {
        Self {
            client,
            task_queue: task_queue.into(),
        }
    }

    /// Run an agent once: one turn, one typed result.
    ///
    /// `run_id` names the workflow execution (idempotency key for the whole
    /// run: re-issuing the same id joins rather than duplicates).
    pub async fn run<O: AgentOutput>(
        &self,
        agent: &str,
        prompt: &str,
        run_id: &str,
    ) -> Result<O, RunnerError> {
        let config = RunConfig {
            interactive: false,
            ..RunConfig::default()
        };
        let output = self.start_and_await(agent, prompt, run_id, config).await?;
        Self::interpret(output)
    }

    /// Run with explicit configuration (budgets, timeouts, interactivity).
    pub async fn run_with_config<O: AgentOutput>(
        &self,
        agent: &str,
        prompt: &str,
        run_id: &str,
        config: RunConfig,
    ) -> Result<O, RunnerError> {
        let output = self.start_and_await(agent, prompt, run_id, config).await?;
        Self::interpret(output)
    }

    /// Start an interactive run and return a handle for the conversation.
    pub async fn start_conversation(
        &self,
        agent: &str,
        prompt: &str,
        run_id: &str,
    ) -> Result<Conversation, RunnerError> {
        self.start_conversation_with_config(agent, prompt, run_id, RunConfig::default())
            .await
    }

    /// Start an interactive run with explicit configuration (budgets,
    /// timeouts, attempts). The run is interactive whatever
    /// `config.interactive` says: a conversation always waits for the next
    /// message.
    pub async fn start_conversation_with_config(
        &self,
        agent: &str,
        prompt: &str,
        run_id: &str,
        config: RunConfig,
    ) -> Result<Conversation, RunnerError> {
        let config = RunConfig {
            interactive: true,
            ..config
        };
        let telemetry = telemetry::ClientRunTelemetry::start(agent, run_id);
        let started = telemetry
            .scope(
                self.client.start_workflow(
                    AgentRun::run,
                    RunInput {
                        agent: agent.to_owned(),
                        prompt: prompt.to_owned(),
                        config,
                        handoff: None,
                    },
                    WorkflowStartOptions::new(self.task_queue.clone(), run_id.to_owned())
                        .id_conflict_policy(WorkflowIdConflictPolicy::UseExisting)
                        .build(),
                ),
            )
            .await;
        if let Err(error) = started {
            telemetry.record_client_failure();
            return Err(RunnerError::Client {
                message: error.to_string(),
            });
        }
        // The handle `start_workflow` returns is typed by the run method's
        // private definition type, which cannot be named outside `run`. A
        // conversation therefore always holds the workflow-id-bound handle —
        // the same kind `resume_conversation` reconstructs — so a conversation
        // behaves identically whether it was started here or reattached.
        Ok(Conversation {
            handle: self.client.get_workflow_handle::<AgentRun>(run_id),
            telemetry: Some(telemetry),
        })
    }

    /// Reattach to an existing interactive run by workflow id.
    ///
    /// The returned handle is process-local, but the conversation is not: a
    /// new process can restore its engine, construct the same task-queue
    /// runner, and recover the handle from the durable `run_id`. This method
    /// does not contact the engine until the caller queries, signals, or ends
    /// the conversation.
    pub fn resume_conversation(&self, run_id: &str) -> Conversation {
        Conversation {
            handle: self.client.get_workflow_handle::<AgentRun>(run_id),
            telemetry: None,
        }
    }

    async fn start_and_await(
        &self,
        agent: &str,
        prompt: &str,
        run_id: &str,
        config: RunConfig,
    ) -> Result<RunOutput, RunnerError> {
        let telemetry = telemetry::ClientRunTelemetry::start(agent, run_id);
        let result = telemetry
            .scope(async {
                let handle = self
                    .client
                    .start_workflow(
                        AgentRun::run,
                        RunInput {
                            agent: agent.to_owned(),
                            prompt: prompt.to_owned(),
                            config,
                            handoff: None,
                        },
                        WorkflowStartOptions::new(self.task_queue.clone(), run_id.to_owned())
                            .id_conflict_policy(WorkflowIdConflictPolicy::UseExisting)
                            .build(),
                    )
                    .await
                    .map_err(|error| RunnerError::Client {
                        message: error.to_string(),
                    })?;
                handle
                    .get_result(WorkflowGetResultOptions::default())
                    .await
                    .map_err(run_failure)
            })
            .await;
        match &result {
            Ok(output) => telemetry.record_completion(output),
            Err(_) => telemetry.record_client_failure(),
        }
        result
    }

    fn interpret<O: AgentOutput>(output: RunOutput) -> Result<O, RunnerError> {
        match output.end {
            RunEnd::Completed | RunEnd::ConversationEnded => {
                O::parse(&output.text).map_err(RunnerError::Output)
            }
            RunEnd::BudgetExceeded { cap } => Err(RunnerError::BudgetExceeded {
                cap: format!("{cap:?}"),
                partial: Box::new(output),
            }),
            RunEnd::GuardrailBlocked { guardrail, reason } => {
                Err(RunnerError::GuardrailBlocked { guardrail, reason })
            }
        }
    }
}

/// Map a run's failed result: a run that failed in a turn carries
/// [`TurnFailure`] details; anything else stays [`RunnerError::Run`].
fn run_failure(error: WorkflowGetResultError) -> RunnerError {
    if let WorkflowGetResultError::Failed(failure) = &error
        && let IncomingError::Application(application) = failure.as_ref()
        && let Ok(Some(details)) = application.details::<TurnFailure>()
    {
        return RunnerError::TurnFailed {
            turn: details.turn,
            error_type: details.error_type,
            message: details.message,
            usage: details.usage,
        };
    }
    RunnerError::Run {
        message: error.to_string(),
    }
}

/// A live interactive run.
pub struct Conversation {
    handle: temporalio_client::WorkflowHandle<Client, AgentRun>,
    /// The run span held open for the conversation's lifetime. Present only
    /// on the process that started the conversation; a reattached handle
    /// follows the run without one.
    telemetry: Option<telemetry::ClientRunTelemetry>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation").finish_non_exhaustive()
    }
}

impl Conversation {
    /// Return the completed turns currently recorded in workflow history.
    ///
    /// In particular, a caller can wait until an approval request appears
    /// here before taking an embedded-engine snapshot. Observing provider-side
    /// output alone would race the workflow task that records the turn.
    pub async fn transcript(&self) -> Result<Vec<TurnRecord>, RunnerError> {
        scoped(
            &self.telemetry,
            self.handle
                .query(AgentRun::transcript, (), WorkflowQueryOptions::default()),
        )
        .await
        .map_err(|error| RunnerError::Client {
            message: error.to_string(),
        })
    }

    /// Queue the next user message as a turn.
    pub async fn send(&self, message: &str) -> Result<(), RunnerError> {
        scoped(
            &self.telemetry,
            self.handle.signal(
                AgentRun::user_message,
                message.to_owned(),
                WorkflowSignalOptions::default(),
            ),
        )
        .await
        .map_err(|error| RunnerError::Client {
            message: error.to_string(),
        })
    }

    /// End the conversation and await the run's final output.
    pub async fn end(self) -> Result<RunOutput, RunnerError> {
        let result = scoped(&self.telemetry, async {
            self.handle
                .signal(
                    AgentRun::end_conversation,
                    (),
                    WorkflowSignalOptions::default(),
                )
                .await
                .map_err(|error| RunnerError::Client {
                    message: error.to_string(),
                })?;
            self.handle
                .get_result(WorkflowGetResultOptions::default())
                .await
                .map_err(run_failure)
        })
        .await;
        if let Some(telemetry) = &self.telemetry {
            match &result {
                Ok(output) => telemetry.record_completion(output),
                Err(_) => telemetry.record_client_failure(),
            }
        }
        result
    }
}

/// Failures surfaced by the runner.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RunnerError {
    /// The request never reached a running workflow (connection, start, or
    /// signal failure).
    #[error("client error: {message}")]
    Client {
        /// Underlying client error text.
        message: String,
    },
    /// The run failed other than in a turn (its workflow was cancelled,
    /// terminated or timed out, or failed for another reason).
    #[error("run failed: {message}")]
    Run {
        /// Underlying failure text.
        message: String,
    },
    /// A turn failed, once its retries (if its error class allows any) were
    /// spent, and the run ended with it.
    #[error("turn {turn} failed ({error_type}): {message}")]
    TurnFailed {
        /// The turn that failed, numbered from 0.
        turn: u32,
        /// The turn's error class, as [`crate::provider::TurnError::error_type`]
        /// names it (`odori::turn::loop_limit`, …), or
        /// `odori::turn::activity_timeout` when the turn's activity timed out.
        error_type: String,
        /// The provider's message.
        message: String,
        /// What the run spent up to the failure, the failed turn's attempts
        /// included as far as the provider reported them.
        usage: RunUsage,
    },
    /// The run completed but its text did not parse as the requested type.
    #[error(transparent)]
    Output(OutputParseError),
    /// A budget cap ended the run before completion.
    #[error("run budget exceeded ({cap})")]
    BudgetExceeded {
        /// The cap that tripped.
        cap: String,
        /// The partial run output, for inspection.
        partial: Box<RunOutput>,
    },
    /// A guardrail rejected the input or an output.
    #[error("guardrail {guardrail:?} blocked the run: {reason}")]
    GuardrailBlocked {
        /// The tripped guardrail.
        guardrail: String,
        /// Its stated reason.
        reason: String,
    },
}
