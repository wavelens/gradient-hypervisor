pub mod client;
pub mod events;
pub mod kinds;
pub mod oidc;
pub mod setup;
pub mod swap;
pub mod workflow;

use crate::config::GitHubActions;
use crate::kinds::Kind;
use crate::launcher::Progress;
use crate::rest::status_of;
use crate::service::ConnectionService;
use crate::state::{Launch, LaunchState};
use anyhow::{bail, ensure};
use client::{DispatchInputs, GitHubClient};
use reqwest::StatusCode;
use uuid::Uuid;
use workflow::{WORKFLOW_FILE, WORKFLOW_PATH, WorkflowAction, decide};

pub const PUBLIC_REPOSITORY_REFUSED: &str = "The runner repository is public. Anyone can read worker logs that include derivation paths and project IDs. Set allowPublicRepo to start workers.";

pub struct GitHubLauncher {
    pub config: GitHubActions,
    pub client: GitHubClient,
}

impl GitHubLauncher {
    pub fn new(config: GitHubActions, client: GitHubClient) -> GitHubLauncher {
        GitHubLauncher { config, client }
    }

    pub fn initial_kinds(&self) -> Vec<Kind> {
        kinds::standard_kinds()
    }

    pub fn allowed_kinds(&self) -> Vec<String> {
        self.config.allowed_kinds.clone()
    }

    pub async fn setup(&self, svc: &ConnectionService) -> Option<Vec<Kind>> {
        setup::setup(svc, self).await
    }

    pub async fn launch(&self, svc: &ConnectionService, kinds: &[&Kind]) -> anyhow::Result<()> {
        let target = async {
            let repository = self.client.repository_info().await?;
            if repository.public && !self.config.allow_public_repo {
                bail!(PUBLIC_REPOSITORY_REFUSED);
            }

            let branch = repository.default_branch;
            ensure!(
                self.workflow_file_is_allowed(&branch).await?,
                "The workflow file in the runner repository changed. Workers don't start until the service restores the file or the admin sets allowEditedWorkflowFile."
            );
            Ok((branch, self.worker_flake(svc).await?))
        }
        .await;
        for kind in kinds {
            let launch_id = Uuid::new_v4();
            let launch = Launch {
                id: launch_id,
                ..Launch::new(&svc.conn.name, &launch_id.to_string(), &kind.label)
            };
            svc.state.insert_launch(&launch).await?;
            let dispatched = match &target {
                Ok((branch, worker_flake)) => {
                    self.dispatch(svc, &launch, kind, branch, worker_flake)
                        .await
                }
                Err(_) => Ok(false),
            };
            if let Err(error) = &dispatched {
                tracing::error!(connection = %svc.conn.name, label = %kind.label, "dispatching worker run: {error:#}");
            }

            if !dispatched.unwrap_or(false) {
                svc.state
                    .close_launch(launch.id, LaunchState::Failed)
                    .await?;
            }
        }

        target.map(|_| ())
    }

    pub async fn progress(&self, launch: &Launch) -> anyhow::Result<Progress> {
        let Some(run_id) = run_id(launch) else {
            return Ok(Progress::Ended);
        };
        let status = match self.client.run(run_id).await {
            Ok(run) => run.status,
            Err(error) if status_of(&error) == Some(StatusCode::NOT_FOUND) => {
                return Ok(Progress::Ended);
            }
            Err(error) => return Err(error),
        };
        Ok(match status.as_str() {
            "completed" => Progress::Ended,
            "in_progress" => Progress::Running,
            _ => Progress::Waiting,
        })
    }

    pub async fn cancel(&self, launch: &Launch) -> anyhow::Result<()> {
        let Some(run_id) = run_id(launch) else {
            return Ok(());
        };
        match self.client.cancel_run(run_id).await {
            Err(error)
                if matches!(
                    status_of(&error),
                    Some(StatusCode::NOT_FOUND | StatusCode::CONFLICT)
                ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    pub async fn workflow_file_is_allowed(&self, git_ref: &str) -> anyhow::Result<bool> {
        if self.config.allow_edited_workflow_file {
            return Ok(true);
        }

        let file = self.client.file(WORKFLOW_PATH, Some(git_ref)).await?;
        let content = file.as_ref().map(|(content, _)| content.as_str());
        Ok(decide(content, env!("CARGO_PKG_VERSION")) == WorkflowAction::Keep)
    }

    async fn worker_flake(&self, svc: &ConnectionService) -> anyhow::Result<String> {
        if let Some(flake) = &self.config.worker_flake {
            return Ok(flake.clone());
        }

        let version = svc.gradient.version().await?;
        Ok(format!("github:wavelens/gradient/v{version}#gradient"))
    }

    async fn dispatch(
        &self,
        svc: &ConnectionService,
        launch: &Launch,
        kind: &Kind,
        branch: &str,
        worker_flake: &str,
    ) -> anyhow::Result<bool> {
        let inputs = DispatchInputs {
            runs_on: kinds::runs_on(kind),
            autoscaler_url: svc.public_url.as_str().trim_end_matches('/').to_owned(),
            connection: svc.conn.name.clone(),
            launch_id: launch.id,
            worker_flake: worker_flake.to_owned(),
            enable_exec: svc.conn.worker_capabilities.exec,
            idle_timeout: svc.conn.idle_timeout,
            max_lifetime: svc.conn.max_lifetime,
            substituters: svc.conn.worker_substituters.join(" "),
            trusted_public_keys: svc.conn.worker_trusted_public_keys.join(" "),
        };
        let run_id = self.client.dispatch(WORKFLOW_FILE, branch, &inputs).await?;
        tracing::info!(connection = %svc.conn.name, run_id, label = %kind.label, "dispatched worker run");
        svc.state.store_github_run_id(launch.id, run_id).await
    }
}

fn run_id(launch: &Launch) -> Option<u64> {
    launch.external_id.parse().ok()
}
