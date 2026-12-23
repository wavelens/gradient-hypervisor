use crate::gradient::RegisteredWorker;
use crate::kinds::Profile;
use crate::rest::status_of;
use crate::service::ConnectionService;
use crate::state::{Launch, LaunchState};
use reqwest::StatusCode;
use std::collections::HashSet;
use uuid::Uuid;

pub async fn finish_launch(svc: &ConnectionService, launch: &Launch) -> anyhow::Result<()> {
    let Some(launch) = svc.state.launch(&svc.conn.name, launch.id).await? else {
        return Ok(());
    };

    if !launch.state.is_open() {
        return Ok(());
    }

    delete_worker(svc, &launch).await?;
    svc.launcher.clean_up(&launch).await?;
    let outcome = if launch.state == LaunchState::Connected {
        LaunchState::Completed
    } else {
        tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, label = %launch.label, "launch ended before its worker connected");
        LaunchState::Failed
    };
    svc.state.close_launch(launch.id, outcome).await?;
    Ok(())
}

pub async fn finish_launch_cancellation(
    svc: &ConnectionService,
    launch: &Launch,
) -> anyhow::Result<()> {
    svc.launcher.cancel(launch).await?;
    delete_worker(svc, launch).await?;
    svc.state.finish_cancel(launch.id).await?;
    tracing::info!(connection = %svc.conn.name, external_id = %launch.external_id, "cancelled unneeded launch");
    Ok(())
}

pub async fn register_worker_for_launch(
    svc: &ConnectionService,
    launch_id: Uuid,
    display_name: &str,
) -> anyhow::Result<Option<RegisteredWorker>> {
    let (gradient, team) = (&svc.gradient, &svc.conn.team);
    let worker = gradient
        .register_team_worker(team, display_name, svc.conn.worker_capabilities)
        .await?;
    let saved = svc.state.set_worker_if_open(launch_id, worker.id).await;
    if matches!(saved, Ok(true)) {
        return Ok(Some(worker));
    }

    gradient.delete_team_worker(team, worker.id).await?;
    saved.map(|_| None)
}

pub async fn delete_worker(svc: &ConnectionService, launch: &Launch) -> anyhow::Result<()> {
    let Some(worker_id) = launch.worker_id else {
        return Ok(());
    };

    match svc
        .gradient
        .delete_team_worker(&svc.conn.team, worker_id)
        .await
    {
        Err(error) if status_of(&error) != Some(StatusCode::NOT_FOUND) => Err(error),
        _ => Ok(()),
    }
}

pub async fn record_connected_workers(svc: &ConnectionService) -> anyhow::Result<HashSet<Uuid>> {
    let mut unavailable_launches = HashSet::new();
    let mut launches = svc.state.open_launches(&svc.conn.name).await?;
    launches.retain(|launch| launch.worker_id.is_some());
    if launches.is_empty() {
        return Ok(unavailable_launches);
    }

    let workers = svc.gradient.team_workers(&svc.conn.team).await?;
    for launch in launches {
        let worker_id = launch.worker_id.map(|id| id.to_string());
        let live = workers
            .iter()
            .find(|worker| Some(&worker.worker_id) == worker_id.as_ref())
            .and_then(|worker| worker.live.clone());
        if launch.state == LaunchState::Connected {
            if live.is_none_or(|live| live.draining) {
                unavailable_launches.insert(launch.id);
            }

            continue;
        }

        let Some(live) = live else {
            continue;
        };
        if svc.conn.worker_capabilities.build {
            if live.architectures.is_empty() {
                continue;
            }

            if svc.launcher.github().is_some() {
                let profile = Profile {
                    systems: live.architectures,
                    features: live.system_features,
                    max_jobs: live.max_concurrent_builds,
                    ram_mb: live.ram_total_mb,
                };
                svc.state
                    .put_profile(&svc.conn.name, &launch.label, &profile)
                    .await?;
                tracing::info!(connection = %svc.conn.name, label = %launch.label, ?profile, "worker connected; profile learned");
            }
        }

        svc.state
            .advance_launch(launch.id, LaunchState::Connected)
            .await?;
    }

    Ok(unavailable_launches)
}
