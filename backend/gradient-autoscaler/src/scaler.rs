use crate::events::{delete_worker, record_connected_workers};
use crate::gradient::TeamDemand;
use crate::kinds::Kind;
use crate::planner::{ConnectionPlanInput, Limits, NoWorkerReason, backed_off_labels, plan};
use crate::service::ConnectionService;
use crate::state::Launch;
use std::collections::HashSet;
use std::sync::Arc;

pub async fn scale(team: &[Arc<ConnectionService>]) -> anyhow::Result<()> {
    let mut connections = Vec::new();
    let mut may_cancel = true;
    for svc in team {
        let (input, is_complete) = connection_planner_input(svc).await?;
        connections.push(input);
        may_cancel &= is_complete;
    }

    let plan = plan(&connections, may_cancel);
    for work in &plan.unassigned {
        let team = team.first().map(|svc| svc.conn.team.as_str());
        if work.reason == NoWorkerReason::LimitReached {
            tracing::info!(team, work = ?work.kind, reason = ?work.reason, "Workers don't start for the waiting work.");
        } else {
            tracing::warn!(team, work = ?work.kind, reason = ?work.reason, "Workers don't start for the waiting work.");
        }
    }

    for (svc, connection) in team.iter().zip(&connections) {
        let unneeded = connection.open.iter();
        for launch in unneeded.filter(|launch| plan.cancel.contains(&launch.id)) {
            cancel(svc, launch).await;
        }
    }

    for (index, (svc, connection)) in team.iter().zip(&connections).enumerate() {
        let launches = plan.launch.iter().filter(|l| l.connection == index);
        let launching: Vec<&Kind> = launches
            .filter_map(|launch| connection.kinds.iter().find(|k| k.label == launch.label))
            .collect();
        if launching.is_empty() {
            continue;
        }

        if let Err(error) = svc.launcher.launch(svc, &launching).await {
            tracing::error!(connection = %svc.conn.name, "starting workers: {error:#}");
        }
    }

    Ok(())
}

async fn connection_planner_input(
    svc: &ConnectionService,
) -> anyhow::Result<(ConnectionPlanInput, bool)> {
    let conn = &svc.conn;
    let mut is_complete = true;
    let demand = svc
        .gradient
        .team_demand(&conn.team, conn.projects.as_deref())
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(connection = %conn.name, "Failed to read demand. The scaler doesn't start or cancel any workers for this connection this round. {error:#}");
            is_complete = false;
            TeamDemand::default()
        });
    let unavailable_launches = match record_connected_workers(svc).await {
        Ok(launches) => launches,
        Err(error) => {
            tracing::warn!(connection = %conn.name, "Failed to read the team workers. This round doesn't cancel the workers on this connection. {error:#}");
            is_complete = false;
            HashSet::new()
        }
    };
    let kinds = svc.kinds().await?;
    let input = ConnectionPlanInput {
        demand,
        capabilities: conn.worker_capabilities,
        open: svc.state.open_launches(&conn.name).await?,
        unavailable_launches,
        paused: backed_off_labels(&svc.state, &conn.name, &kinds).await?,
        kinds,
        limits: Limits {
            allowed: svc.launcher.allowed_kinds(),
            max_launches: conn.max_launches,
            max_launches_per_kind: conn.max_launches_per_kind,
        },
    };
    Ok((input, is_complete))
}

async fn cancel(svc: &ConnectionService, launch: &Launch) {
    match svc.state.claim_cancel(launch.id).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::error!(connection = %svc.conn.name, "recording cancelled launch: {error:#}");
            return;
        }
    }

    let result = match svc.launcher.cancel(launch).await {
        Ok(()) => delete_worker(svc, launch).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => {
            tracing::info!(connection = %svc.conn.name, external_id = %launch.external_id, "cancelled unneeded launch")
        }
        Err(error) => {
            tracing::warn!(connection = %svc.conn.name, external_id = %launch.external_id, "cancelling launch: {error:#}")
        }
    }
}
