use crate::events::finish_launch;
use crate::service::ConnectionService;
use crate::state::LaunchState;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct WorkflowRunEvent {
    pub action: String,
    pub workflow_run: RunPayload,
}

#[derive(Debug, Deserialize)]
pub struct RunPayload {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowJobEvent {
    pub action: String,
    pub workflow_job: JobPayload,
}

#[derive(Debug, Deserialize)]
pub struct JobPayload {
    pub run_id: u64,
}

pub async fn on_workflow_run(
    svc: &ConnectionService,
    event: &WorkflowRunEvent,
) -> anyhow::Result<()> {
    let run_id = event.workflow_run.id.to_string();
    let Some(launch) = svc
        .state
        .launch_by_external_id(&svc.conn.name, &run_id)
        .await?
    else {
        return Ok(());
    };

    let advance = async |to| svc.state.advance_launch(launch.id, to).await.map(|_| ());
    match event.action.as_str() {
        "requested" => advance(LaunchState::Queued).await,
        "in_progress" => advance(LaunchState::Running).await,
        "completed" => {
            finish_launch(svc, &launch).await?;
            svc.wake.notify_one();
            Ok(())
        }
        _ => Ok(()),
    }
}

pub async fn on_workflow_job(
    svc: &ConnectionService,
    event: &WorkflowJobEvent,
) -> anyhow::Result<()> {
    let run_id = event.workflow_job.run_id.to_string();
    let Some(launch) = svc
        .state
        .launch_by_external_id(&svc.conn.name, &run_id)
        .await?
    else {
        return Ok(());
    };

    let advance = async |to| svc.state.advance_launch(launch.id, to).await.map(|_| ());
    match event.action.as_str() {
        "queued" => advance(LaunchState::Queued).await,
        "in_progress" => advance(LaunchState::Running).await,
        _ => Ok(()),
    }
}
