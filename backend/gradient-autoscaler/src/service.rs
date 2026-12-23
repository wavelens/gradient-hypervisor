use crate::config::Connection;
use crate::gradient::GradientClient;
use crate::kinds::{Kind, apply_learned};
use crate::launcher::Launcher;
use crate::state::State;
use std::sync::{Arc, RwLock};
use tokio::sync::Notify;
use url::Url;

pub struct ConnectionService {
    pub conn: Connection,
    pub public_url: Url,
    pub gradient: GradientClient,
    pub launcher: Launcher,
    pub state: State,
    pub wake: Arc<Notify>,
    discovered_kinds: RwLock<Vec<Kind>>,
}

impl ConnectionService {
    pub fn new(
        conn: Connection,
        public_url: Url,
        gradient: GradientClient,
        launcher: Launcher,
        state: State,
        wake: Arc<Notify>,
    ) -> ConnectionService {
        let discovered_kinds = RwLock::new(launcher.initial_kinds());
        ConnectionService {
            conn,
            public_url,
            gradient,
            launcher,
            state,
            wake,
            discovered_kinds,
        }
    }

    pub fn endpoint(&self, kind: &str) -> String {
        let base = self.public_url.as_str().trim_end_matches('/');
        format!("{base}/c/{}/{kind}", self.conn.name)
    }

    pub fn set_kinds(&self, kinds: Vec<Kind>) {
        *self.discovered_kinds.write().expect("kinds lock") = kinds;
    }

    pub fn last_listed_kinds_in_group(&self, in_group: impl Fn(&Kind) -> bool) -> Vec<Kind> {
        let kinds = self.discovered_kinds.read().expect("kinds lock");
        kinds
            .iter()
            .filter(|kind| in_group(kind))
            .cloned()
            .collect()
    }

    pub async fn kinds(&self) -> anyhow::Result<Vec<Kind>> {
        let mut kinds = self.discovered_kinds.read().expect("kinds lock").clone();
        if self.launcher.github().is_none() {
            return Ok(kinds);
        }

        let labels: Vec<String> = kinds.iter().map(|kind| kind.label.clone()).collect();
        for label in labels {
            if let Some(profile) = self.state.profile(&self.conn.name, &label).await? {
                apply_learned(&mut kinds, &label, profile);
            }
        }

        Ok(kinds)
    }
}
