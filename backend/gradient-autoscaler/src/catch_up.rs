use crate::events::{
    delete_worker, finish_launch, finish_launch_cancellation, record_connected_workers,
};
use crate::launcher::Progress;
use crate::scaler::scale;
use crate::service::ConnectionService;
use crate::setup::setup;
use crate::state::LaunchState;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::time::{MissedTickBehavior, sleep, timeout};

const DEBOUNCE: Duration = Duration::from_secs(2);
const WORKER_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const MAX_MACHINE_WAIT: time::Duration = time::Duration::minutes(30);

pub async fn run_team_connections(team: Vec<Arc<ConnectionService>>, interval: Duration) {
    let Some(wake) = team.first().map(|svc| svc.wake.clone()) else {
        return;
    };
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut worker_check = tokio::time::interval(WORKER_CHECK_INTERVAL);
    worker_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => catch_up(&team).await,
            () = wake.notified() => {
                sleep(DEBOUNCE).await;
                let _ = timeout(Duration::ZERO, wake.notified()).await;
                reconcile_and_scale(&team).await;
            }
            _ = worker_check.tick() => {
                for svc in &team {
                    check_workers(svc).await;
                }
            }
        }
    }
}

pub async fn catch_up(team: &[Arc<ConnectionService>]) {
    for svc in team {
        setup(svc).await;
    }

    reconcile_and_scale(team).await;
}

async fn reconcile_and_scale(team: &[Arc<ConnectionService>]) {
    for svc in team {
        if let Err(error) = reconcile(svc).await {
            tracing::warn!(connection = %svc.conn.name, "reconciling launches: {error:#}");
        }
    }

    if let Err(error) = scale(team).await {
        let team = team.first().map(|svc| svc.conn.team.as_str());
        tracing::warn!(team, "scaling: {error:#}");
    }
}

async fn check_workers(svc: &ConnectionService) {
    let result = async {
        let open = svc.state.open_launches(&svc.conn.name).await?;
        let mut waiting = open.iter().filter(|l| l.state < LaunchState::Connected);
        if waiting.any(|launch| launch.worker_id.is_some()) {
            record_connected_workers(svc).await?;
        }

        anyhow::Ok(())
    };
    if let Err(error) = result.await {
        tracing::warn!(connection = %svc.conn.name, "reading team workers: {error:#}");
    }
}

async fn reconcile(svc: &ConnectionService) -> anyhow::Result<()> {
    for launch in svc.state.cancelling_launches(&svc.conn.name).await? {
        if let Err(error) = finish_launch_cancellation(svc, &launch).await {
            tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, "cancelling launch: {error:#}");
        }
    }

    check_workers(svc).await;
    for launch in svc.state.open_launches(&svc.conn.name).await? {
        let progress = match svc.launcher.progress(&launch).await {
            Ok(progress) => progress,
            Err(error) => {
                tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, "reading launch progress: {error:#}");
                continue;
            }
        };
        let advance = async |to| svc.state.advance_launch(launch.id, to).await.map(|_| ());
        let waited = OffsetDateTime::now_utc() - launch.dispatched_at;
        let result = match progress {
            Progress::Ended => finish_launch(svc, &launch).await,
            Progress::Running => advance(LaunchState::Running).await,
            Progress::Waiting if waited > MAX_MACHINE_WAIT => {
                tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, label = %launch.label, "The worker got no machine in 30 minutes.");
                let stopped = async {
                    svc.launcher.cancel(&launch).await?;
                    delete_worker(svc, &launch).await?;
                    svc.state.close_launch(launch.id, LaunchState::Failed).await
                };
                stopped.await.map(|_| ())
            }
            Progress::Waiting => advance(LaunchState::Queued).await,
        };
        if let Err(error) = result {
            tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, "closing launch: {error:#}");
        }
    }

    Ok(())
}
