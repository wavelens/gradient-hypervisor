use crate::events::register_worker_for_launch;
use crate::github::oidc::Claims;
use crate::gradient::worker_server_url;
use crate::service::ConnectionService;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct SwapRequest {
    pub token: String,
    pub launch_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwapResponse {
    pub server_url: String,
    pub team: Uuid,
    pub worker_id: Uuid,
    pub token: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SwapError {
    #[error("token of repository {0} does not belong to this connection")]
    WrongRepository(String),
    #[error("no open launch matches this run")]
    UnknownLaunch,
    #[error("this launch already received its worker token")]
    AlreadySwapped,
    #[error("{0:#}")]
    Failed(#[from] anyhow::Error),
}

pub async fn swap(
    svc: &ConnectionService,
    claims: &Claims,
    launch_id: Uuid,
) -> Result<SwapResponse, SwapError> {
    let github = svc.launcher.github().ok_or(SwapError::UnknownLaunch)?;
    if !claims
        .repository
        .eq_ignore_ascii_case(&github.config.repository)
    {
        return Err(SwapError::WrongRepository(claims.repository.clone()));
    }

    let run_id = claims.run_id.to_string();
    let launch = svc
        .state
        .launch(&svc.conn.name, launch_id)
        .await?
        .filter(|launch| launch.external_id == run_id && launch.state.is_open())
        .ok_or(SwapError::UnknownLaunch)?;
    let server_url = worker_server_url(&svc.conn.gradient_url)?;
    if !svc.state.mark_swapped(launch.id).await? {
        return Err(SwapError::AlreadySwapped);
    }

    let display_name = format!("gha-{}-{}", claims.run_id, claims.run_attempt);
    let worker = match register_worker_for_launch(svc, launch.id, &display_name).await {
        Ok(worker) => worker.ok_or(SwapError::UnknownLaunch)?,
        Err(error) => {
            svc.state.unmark_swapped(launch.id).await?;
            return Err(error.into());
        }
    };
    Ok(SwapResponse {
        server_url,
        team: worker.team,
        worker_id: worker.id,
        token: worker.token,
    })
}
