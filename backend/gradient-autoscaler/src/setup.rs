use crate::events::delete_leftover_launch_workers;
use crate::gradient::TeamWebhook;
use crate::service::ConnectionService;
use crate::state::SecretKind;

const HOOK_NAME: &str = "gradient-autoscaler";
const GRADIENT_EVENTS: [&str; 1] = ["worker.demand"];

pub async fn setup(svc: &ConnectionService) {
    report(
        svc,
        "Gradient team webhook",
        "the Admin role in the team",
        gradient_hook(svc).await,
    );
    if let Err(error) = delete_leftover_launch_workers(svc).await {
        tracing::warn!(connection = %svc.conn.name, "deleting leftover team workers: {error:#}");
    }

    if let Err(error) = svc.state.delete_old_ended_launches(&svc.conn.name).await {
        tracing::warn!(connection = %svc.conn.name, "deleting old launches: {error:#}");
    }

    if let Some(kinds) = svc.launcher.setup(svc).await {
        svc.set_kinds(kinds);
    }
}

pub fn report(svc: &ConnectionService, step: &str, needs: &str, result: anyhow::Result<()>) {
    if let Err(error) = result {
        tracing::error!(
            connection = %svc.conn.name,
            "setting up the {step} failed; it needs {needs}: {error:#}"
        );
    }
}

pub fn webhook_matches_expected(active: bool, events: &[String], expected: &[&str]) -> bool {
    active
        && events.len() == expected.len()
        && expected.iter().all(|e| events.iter().any(|x| x == e))
}

async fn gradient_hook(svc: &ConnectionService) -> anyhow::Result<()> {
    let (team, url) = (&svc.conn.team, svc.endpoint("gradient"));
    let name = format!("{HOOK_NAME}-{}", svc.conn.name);
    let hooks = svc.gradient.team_webhooks(team).await?;
    let Some(hook) = find_connection_webhook(&hooks, &url, &name) else {
        let created = svc
            .gradient
            .create_team_webhook(team, &name, &url, &GRADIENT_EVENTS)
            .await?;
        return store_gradient_secret(svc, &created).await;
    };

    let stored = svc
        .state
        .secret(&svc.conn.name, SecretKind::GradientHook)
        .await?;
    if stored.is_none() || hook.url != url {
        let rotated = svc
            .gradient
            .rotate_team_webhook_secret(team, hook.id)
            .await?;
        store_gradient_secret(svc, &rotated).await?;
    }

    if hook.url != url || !webhook_matches_expected(hook.active, &hook.events, &GRADIENT_EVENTS) {
        svc.gradient
            .update_team_webhook(team, hook.id, &url, &GRADIENT_EVENTS)
            .await?;
        tracing::info!(connection = %svc.conn.name, "Gradient team webhook repaired");
    }

    Ok(())
}

fn find_connection_webhook<'a>(
    hooks: &'a [TeamWebhook],
    url: &str,
    name: &str,
) -> Option<&'a TeamWebhook> {
    let with_url = hooks.iter().find(|hook| hook.url == url);
    with_url.or_else(|| hooks.iter().find(|hook| hook.name == name))
}

async fn store_gradient_secret(svc: &ConnectionService, secret: &str) -> anyhow::Result<()> {
    svc.state
        .put_secret(&svc.conn.name, SecretKind::GradientHook, secret)
        .await?;
    tracing::info!(connection = %svc.conn.name, "Gradient team webhook ready");
    Ok(())
}
