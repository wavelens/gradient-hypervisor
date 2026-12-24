use crate::config::WorkerCapabilities;
use crate::gradient::TeamDemand;
use crate::kinds::{Kind, covers};
use crate::state::{Launch, State};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const FAILURES_BEFORE_BACKOFF: u32 = 2;
const BACKOFF: Duration = Duration::minutes(10);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub launch: Vec<WorkerLaunch>,
    pub cancel: Vec<Uuid>,
    pub unassigned: Vec<UnassignedWaitingWork>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerLaunch {
    pub connection: usize,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnassignedWaitingWork {
    pub kind: WaitingWorkKind,
    pub reason: NoWorkerReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoWorkerReason {
    NoKind,
    Paused,
    LimitReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingWorkKind {
    Build {
        system: String,
        features: Vec<String>,
    },
    Network,
    Secrets,
    Evaluation,
    Exec,
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub allowed: Vec<String>,
    pub max_launches: u32,
    pub max_launches_per_kind: u32,
}

#[derive(Debug, Clone)]
pub struct ConnectionPlanInput {
    pub demand: TeamDemand,
    pub capabilities: WorkerCapabilities,
    pub open: Vec<Launch>,
    pub unavailable_launches: HashSet<Uuid>,
    pub kinds: Vec<Kind>,
    pub limits: Limits,
    pub paused: HashSet<String>,
}

struct WaitingWork {
    kind: WaitingWorkKind,
    connections: Vec<usize>,
}

struct Planner<'a> {
    connections: &'a [ConnectionPlanInput],
    used: HashSet<Uuid>,
    counts: Vec<HashMap<&'a str, u32>>,
    plan: Plan,
}

pub fn plan(connections: &[ConnectionPlanInput], may_cancel: bool) -> Plan {
    let mut planner = Planner {
        connections,
        used: HashSet::new(),
        counts: Vec::new(),
        plan: Plan::default(),
    };
    let mut remaining = waiting_work(connections);
    remaining.retain(|work| !planner.open_launch_covers(&work.kind));
    planner.keep_open_trials();
    if may_cancel {
        planner.cancel_unneeded();
    }

    planner.count_open_launches();
    for work in remaining {
        planner.launch_for(work);
    }

    planner.launch_trials();
    planner.plan
}

pub async fn backed_off_labels(
    state: &State,
    connection: &str,
    kinds: &[Kind],
) -> anyhow::Result<HashSet<String>> {
    let now = OffsetDateTime::now_utc();
    let mut labels = HashSet::new();
    for kind in kinds {
        let failed = state
            .all_recent_launches_failed_after(
                connection,
                &kind.label,
                FAILURES_BEFORE_BACKOFF,
                now - BACKOFF,
            )
            .await?;
        if failed {
            labels.insert(kind.label.clone());
        }
    }
    Ok(labels)
}

fn waiting_work(connections: &[ConnectionPlanInput]) -> Vec<WaitingWork> {
    let mut all: Vec<WaitingWork> = Vec::new();
    for (index, connection) in connections.iter().enumerate() {
        for kind in connection.waiting_work_kinds() {
            match all.iter_mut().find(|work| work.kind == kind) {
                Some(work) => work.connections.push(index),
                None => all.push(WaitingWork {
                    kind,
                    connections: vec![index],
                }),
            }
        }
    }

    all.sort_by_key(|work| match &work.kind {
        WaitingWorkKind::Build { features, .. } => (0, Reverse(features.len())),
        _ => (1, Reverse(0)),
    });
    all
}

fn kind_covers_wait(kind: &Kind, work: &WaitingWorkKind) -> bool {
    match (work, &kind.profile) {
        (WaitingWorkKind::Build { system, features }, Some(profile)) => {
            covers(profile, system, features)
        }
        (WaitingWorkKind::Build { .. }, None) => false,
        _ => true,
    }
}

impl WorkerCapabilities {
    fn can_do(self, work: &WaitingWorkKind) -> bool {
        match work {
            WaitingWorkKind::Build { .. } => self.build,
            WaitingWorkKind::Network => self.network,
            WaitingWorkKind::Secrets => self.network && self.secrets,
            WaitingWorkKind::Evaluation => self.eval,
            WaitingWorkKind::Exec => self.exec,
        }
    }
}

impl ConnectionPlanInput {
    fn waiting_work_kinds(&self) -> Vec<WaitingWorkKind> {
        let demand = &self.demand;
        let builds = demand.builds.iter().filter(|build| build.build_count > 0);
        let mut kinds: Vec<WaitingWorkKind> = builds
            .map(|build| {
                let mut features = build.required_features.clone();
                features.sort();
                WaitingWorkKind::Build {
                    system: build.architecture.clone(),
                    features,
                }
            })
            .collect();
        for (count, kind) in [
            (demand.network, WaitingWorkKind::Network),
            (demand.secrets, WaitingWorkKind::Secrets),
            (demand.eval, WaitingWorkKind::Evaluation),
            (demand.exec, WaitingWorkKind::Exec),
        ] {
            if count > 0 {
                kinds.push(kind);
            }
        }

        kinds.retain(|kind| self.capabilities.can_do(kind));
        kinds
    }

    fn kind(&self, label: &str) -> Option<&Kind> {
        self.kinds.iter().find(|kind| kind.label == label)
    }

    fn trial_kinds(&self) -> impl Iterator<Item = &Kind> {
        let has_builds = self
            .waiting_work_kinds()
            .iter()
            .any(|kind| matches!(kind, WaitingWorkKind::Build { .. }));
        self.kinds.iter().filter(move |kind| {
            has_builds && kind.profile.is_none() && self.limits.allowed.contains(&kind.label)
        })
    }

    fn launch_covers(&self, launch: &Launch, work: &WaitingWorkKind) -> bool {
        self.capabilities.can_do(work)
            && !self.unavailable_launches.contains(&launch.id)
            && self
                .kind(&launch.label)
                .is_some_and(|kind| kind_covers_wait(kind, work))
    }
}

impl<'a> Planner<'a> {
    fn open_launch_covers(&mut self, work: &WaitingWorkKind) -> bool {
        let covering = self
            .connections
            .iter()
            .flat_map(|connection| {
                connection
                    .open
                    .iter()
                    .map(move |launch| (connection, launch))
            })
            .filter(|(connection, launch)| connection.launch_covers(launch, work))
            .map(|(_, launch)| launch)
            .max_by_key(|launch| (self.used.contains(&launch.id), launch.state));
        if let Some(launch) = covering {
            self.used.insert(launch.id);
        }

        covering.is_some()
    }

    fn keep_open_trials(&mut self) {
        for connection in self.connections {
            for kind in connection.trial_kinds() {
                let trials = connection.open.iter().filter(|l| l.label == kind.label);
                self.used.extend(trials.map(|launch| launch.id));
            }
        }
    }

    fn cancel_unneeded(&mut self) {
        for connection in self.connections {
            let unneeded = connection.open.iter().filter(|launch| {
                !self.used.contains(&launch.id)
                    && !launch.swapped
                    && launch.state.is_waiting_for_runner()
                    && connection.kind(&launch.label).is_some()
            });
            self.plan.cancel.extend(unneeded.map(|launch| launch.id));
        }
    }

    fn count_open_launches(&mut self) {
        for connection in self.connections {
            let mut counts = HashMap::new();
            for launch in &connection.open {
                if !self.plan.cancel.contains(&launch.id) {
                    *counts.entry(launch.label.as_str()).or_default() += 1;
                }
            }

            self.counts.push(counts);
        }
    }

    fn launch_for(&mut self, work: WaitingWork) {
        let planned_covers = self.plan.launch.iter().any(|launch| {
            let connection = &self.connections[launch.connection];
            connection.capabilities.can_do(&work.kind)
                && connection
                    .kind(&launch.label)
                    .is_some_and(|kind| kind_covers_wait(kind, &work.kind))
        });
        if planned_covers {
            return;
        }

        let connections = self.connections;
        let covering: Vec<(usize, &Kind)> = work
            .connections
            .iter()
            .flat_map(|&index| {
                let kinds = connections[index].kinds.iter();
                kinds.map(move |kind| (index, kind))
            })
            .filter(|(index, kind)| {
                connections[*index].limits.allowed.contains(&kind.label)
                    && kind_covers_wait(kind, &work.kind)
            })
            .collect();
        let startable: Vec<(usize, &Kind)> = covering
            .iter()
            .copied()
            .filter(|(index, kind)| !connections[*index].paused.contains(&kind.label))
            .collect();
        let is_build = matches!(work.kind, WaitingWorkKind::Build { .. });
        let cheapest = startable
            .iter()
            .filter(|(index, kind)| self.is_below_limits(*index, &kind.label))
            .min_by_key(|(_, kind)| {
                let runs_linux = kind.profile.as_ref().is_some_and(|p| p.runs_linux());
                (!is_build && !runs_linux, kind.cost)
            });
        let reason = match cheapest {
            Some(&(connection, kind)) => return self.launch(connection, &kind.label),
            None if covering.is_empty() => NoWorkerReason::NoKind,
            None if startable.is_empty() => NoWorkerReason::Paused,
            None => NoWorkerReason::LimitReached,
        };
        self.plan.unassigned.push(UnassignedWaitingWork {
            kind: work.kind,
            reason,
        });
    }

    fn launch_trials(&mut self) {
        for (index, connection) in self.connections.iter().enumerate() {
            for kind in connection.trial_kinds() {
                if !self.counts[index].contains_key(kind.label.as_str())
                    && !connection.paused.contains(&kind.label)
                    && self.is_below_limits(index, &kind.label)
                {
                    self.launch(index, &kind.label);
                }
            }
        }

        let trial_runs = self
            .connections
            .iter()
            .zip(&self.counts)
            .any(|(c, counts)| {
                c.trial_kinds()
                    .any(|kind| counts.contains_key(kind.label.as_str()))
            });
        if trial_runs {
            self.plan.unassigned.retain(|work| {
                work.reason != NoWorkerReason::NoKind
                    || !matches!(work.kind, WaitingWorkKind::Build { .. })
            });
        }
    }

    fn is_below_limits(&self, connection: usize, label: &str) -> bool {
        let limits = &self.connections[connection].limits;
        let counts = &self.counts[connection];
        counts.values().sum::<u32>() < limits.max_launches
            && counts.get(label).copied().unwrap_or_default() < limits.max_launches_per_kind
    }

    fn launch(&mut self, connection: usize, label: &'a str) {
        *self.counts[connection].entry(label).or_default() += 1;
        self.plan.launch.push(WorkerLaunch {
            connection,
            label: label.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::kinds::standard_kinds;
    use crate::gradient::UnmetRequirement;
    use crate::kinds::Profile;
    use crate::state::LaunchState;

    fn builds(requirements: &[(&str, &[&str])]) -> TeamDemand {
        TeamDemand {
            builds: requirements
                .iter()
                .map(|(system, features)| UnmetRequirement {
                    architecture: (*system).into(),
                    required_features: features.iter().map(|f| (*f).into()).collect(),
                    build_count: 5,
                })
                .collect(),
            ..TeamDemand::default()
        }
    }

    fn evaluations() -> TeamDemand {
        TeamDemand {
            eval: 1,
            ..TeamDemand::default()
        }
    }

    fn build(system: &str, features: &[&str]) -> WaitingWorkKind {
        WaitingWorkKind::Build {
            system: system.into(),
            features: features.iter().map(|f| (*f).into()).collect(),
        }
    }

    fn unassigned(kind: WaitingWorkKind, reason: NoWorkerReason) -> UnassignedWaitingWork {
        UnassignedWaitingWork { kind, reason }
    }

    fn github(demand: TeamDemand) -> ConnectionPlanInput {
        ConnectionPlanInput {
            demand,
            capabilities: WorkerCapabilities::default(),
            open: vec![],
            unavailable_launches: HashSet::new(),
            kinds: standard_kinds(),
            limits: Limits {
                allowed: vec!["ubuntu-latest".into(), "ubuntu-24.04-arm".into()],
                max_launches: 4,
                max_launches_per_kind: 2,
            },
            paused: HashSet::new(),
        }
    }

    fn with_kind(
        mut input: ConnectionPlanInput,
        label: &str,
        cost: u32,
        profile: Option<Profile>,
    ) -> ConnectionPlanInput {
        input.kinds.push(Kind {
            label: label.into(),
            cost,
            profile,
        });
        input.limits.allowed.push(label.into());
        input
    }

    fn pools(
        demand: TeamDemand,
        pool: &str,
        system: &str,
        features: &[&str],
    ) -> ConnectionPlanInput {
        let mut input = github(demand);
        input.kinds.clear();
        input.limits.allowed.clear();
        with_kind(
            input,
            pool,
            0,
            Some(Profile::new(system, features, 4, None)),
        )
    }

    fn open(label: &str, state: LaunchState) -> Launch {
        Launch {
            state,
            ..Launch::new("ops", &Uuid::new_v4().to_string(), label)
        }
    }

    fn launches(plan: &Plan) -> Vec<(usize, &str)> {
        let launches = plan.launch.iter();
        launches.map(|l| (l.connection, l.label.as_str())).collect()
    }

    #[test]
    fn one_launch_does_all_work_it_can() {
        let demand = builds(&[
            ("x86_64-linux", &[]),
            ("x86_64-linux", &["kvm"]),
            ("aarch64-linux", &[]),
        ]);
        let plan = plan(&[github(demand)], true);
        assert_eq!(
            launches(&plan),
            [(0, "ubuntu-latest"), (0, "ubuntu-24.04-arm")]
        );
        assert!(plan.cancel.is_empty() && plan.unassigned.is_empty());
    }

    #[test]
    fn connections_of_a_team_start_one_worker_for_the_same_work() {
        let demand = builds(&[("x86_64-linux", &[])]);
        let hosted = github(demand.clone());
        let pool = pools(demand, "x86", "x86_64-linux", &[]);
        let first = plan(&[hosted.clone(), pool.clone()], true);
        assert_eq!(launches(&first), [(1, "x86")]);

        let mut busy = pool;
        busy.open = vec![open("x86", LaunchState::Queued)];
        assert_eq!(plan(&[hosted, busy], true), Plan::default());
    }

    #[test]
    fn open_launch_of_a_connection_with_unknown_demand_still_counts() {
        let mut unknown = pools(TeamDemand::default(), "x86", "x86_64-linux", &[]);
        unknown.open = vec![open("x86", LaunchState::Queued)];
        let hosted = github(builds(&[("x86_64-linux", &[])]));
        assert_eq!(plan(&[hosted, unknown], false), Plan::default());
    }

    #[test]
    fn work_goes_only_to_connections_that_report_it() {
        let demand = builds(&[("x86_64-linux", &[])]);
        let pool = pools(TeamDemand::default(), "x86", "x86_64-linux", &[]);
        let plan = plan(&[github(demand), pool], true);
        assert_eq!(launches(&plan), [(0, "ubuntu-latest")]);
    }

    #[test]
    fn connection_without_the_capability_gets_no_work() {
        let mut evaluates_not = pools(evaluations(), "x86", "x86_64-linux", &[]);
        evaluates_not.capabilities.eval = false;
        evaluates_not.open = vec![open("x86", LaunchState::Running)];
        let plan = plan(&[evaluates_not, github(evaluations())], true);
        assert_eq!(launches(&plan), [(1, "ubuntu-latest")]);
    }

    #[test]
    fn secrets_need_a_worker_with_network() {
        let demand = TeamDemand {
            secrets: 1,
            ..TeamDemand::default()
        };
        let mut offline = github(demand);
        offline.capabilities.network = false;
        assert_eq!(plan(&[offline], true), Plan::default());
    }

    #[test]
    fn exec_jobs_need_a_worker_with_exec() {
        let mut input = github(TeamDemand {
            exec: 1,
            ..TeamDemand::default()
        });
        input.capabilities.exec = false;
        assert_eq!(plan(&[input.clone()], true), Plan::default());

        input.capabilities.exec = true;
        assert_eq!(launches(&plan(&[input], true)), [(0, "ubuntu-latest")]);
    }

    #[test]
    fn existing_open_launch_covers_requirement() {
        let mut input = github(builds(&[("x86_64-linux", &["kvm"])]));
        input.open = vec![open("ubuntu-latest", LaunchState::Queued)];
        assert_eq!(plan(&[input], true), Plan::default());
    }

    #[test]
    fn worker_that_takes_no_new_work_is_replaced() {
        let mut input = github(builds(&[("x86_64-linux", &[])]));
        input.open = vec![open("ubuntu-latest", LaunchState::Connected)];
        input.unavailable_launches = HashSet::from([input.open[0].id]);
        let plan = plan(&[input], true);
        assert_eq!(launches(&plan), [(0, "ubuntu-latest")]);
        assert!(plan.cancel.is_empty());
    }

    #[test]
    fn evaluations_prefer_linux_and_accept_any_kind() {
        let launched = plan(&[github(evaluations())], true);
        assert_eq!(launches(&launched), [(0, "ubuntu-latest")]);

        let mut running = github(evaluations());
        running.open = vec![open("ubuntu-24.04-arm", LaunchState::Running)];
        assert_eq!(plan(&[running], true), Plan::default());

        let mut macos_only = github(evaluations());
        macos_only.limits.allowed = vec!["macos-latest".into()];
        assert_eq!(launches(&plan(&[macos_only], true)), [(0, "macos-latest")]);
    }

    #[test]
    fn builtin_builds_run_on_every_kind() {
        let plan = plan(&[github(builds(&[("builtin", &[])]))], true);
        assert_eq!(launches(&plan), [(0, "ubuntu-latest")]);
    }

    #[test]
    fn limits_are_respected_and_reported() {
        let mut input = github(builds(&[
            ("x86_64-linux", &["kvm"]),
            ("aarch64-linux", &[]),
        ]));
        input.limits.max_launches = 1;
        let plan = plan(&[input], true);
        assert_eq!(launches(&plan), [(0, "ubuntu-latest")]);
        assert_eq!(
            plan.unassigned,
            [unassigned(
                build("aarch64-linux", &[]),
                NoWorkerReason::LimitReached
            )]
        );
    }

    #[test]
    fn next_kind_starts_when_the_cheapest_is_at_its_limit() {
        let demand = builds(&[("x86_64-linux", &["big-parallel"])]);
        let large = Profile::new("x86_64-linux", &["big-parallel"], 16, None);
        let mut input = with_kind(github(demand), "large", 16, Some(large));
        input.open = vec![
            open("ubuntu-latest", LaunchState::Connected),
            open("ubuntu-latest", LaunchState::Connected),
        ];
        input.unavailable_launches = input.open.iter().map(|launch| launch.id).collect();
        assert_eq!(launches(&plan(&[input], true)), [(0, "large")]);
    }

    #[test]
    fn cancelled_launches_do_not_count_towards_the_limits() {
        let mut input = github(builds(&[("aarch64-linux", &[])]));
        input.limits.max_launches = 1;
        input.open = vec![open("ubuntu-latest", LaunchState::Queued)];
        let id = input.open[0].id;
        let plan = plan(&[input], true);
        assert_eq!(plan.cancel, [id]);
        assert_eq!(launches(&plan), [(0, "ubuntu-24.04-arm")]);
    }

    #[test]
    fn paused_kind_is_skipped_and_reported() {
        let demand = builds(&[("aarch64-linux", &[]), ("x86_64-linux", &[])]);
        let mut input = github(demand);
        input.paused = HashSet::from(["ubuntu-24.04-arm".to_string()]);
        let plan = plan(&[input], true);
        assert_eq!(launches(&plan), [(0, "ubuntu-latest")]);
        assert_eq!(
            plan.unassigned,
            [unassigned(
                build("aarch64-linux", &[]),
                NoWorkerReason::Paused
            )]
        );
    }

    #[test]
    fn unneeded_queued_launch_is_cancelled() {
        let mut input = github(builds(&[("aarch64-linux", &[])]));
        input.open = vec![
            open("ubuntu-latest", LaunchState::Queued),
            open("ubuntu-latest", LaunchState::Running),
            open("ubuntu-24.04-arm", LaunchState::Dispatched),
        ];
        let unneeded = input.open[0].id;
        let first = plan(std::slice::from_ref(&input), true);
        assert_eq!(first.cancel, [unneeded]);
        assert!(first.launch.is_empty());
        assert!(plan(&[input], false).cancel.is_empty());
    }

    #[test]
    fn swapped_or_unknown_launch_is_not_cancelled() {
        let mut input = github(TeamDemand::default());
        input.open = vec![
            Launch {
                swapped: true,
                ..open("ubuntu-latest", LaunchState::Queued)
            },
            open("rack-1", LaunchState::Queued),
        ];
        assert_eq!(plan(&[input], true), Plan::default());
    }

    #[test]
    fn work_without_a_kind_is_reported() {
        let demand = builds(&[("aarch64-darwin", &[]), ("x86_64-linux", &["cuda"])]);
        let plan = plan(&[github(demand)], true);
        assert!(plan.launch.is_empty());
        assert_eq!(
            plan.unassigned,
            [
                unassigned(build("x86_64-linux", &["cuda"]), NoWorkerReason::NoKind),
                unassigned(build("aarch64-darwin", &[]), NoWorkerReason::NoKind),
            ]
        );
    }

    #[test]
    fn cheapest_covering_kind_starts() {
        let start = |features: &[&str]| {
            let demand = builds(&[("x86_64-linux", features)]);
            let rack = Profile::new("x86_64-linux", &["big-parallel"], 8, None);
            let plan = plan(&[with_kind(github(demand), "rack-1", 0, Some(rack))], true);
            plan.launch[0].label.clone()
        };
        assert_eq!(start(&["big-parallel"]), "rack-1");
        assert_eq!(start(&["kvm"]), "ubuntu-latest");
    }

    #[test]
    fn macos_starts_only_when_allowed() {
        let mut input = github(builds(&[("aarch64-darwin", &[])]));
        assert!(plan(std::slice::from_ref(&input), true).launch.is_empty());
        input.limits.allowed.push("macos-latest".into());
        assert_eq!(launches(&plan(&[input], true)), [(0, "macos-latest")]);
    }

    #[test]
    fn unknown_kind_gets_one_trial_launch() {
        let demand = builds(&[("riscv64-linux", &[]), ("x86_64-linux", &[])]);
        let mut input = with_kind(github(demand), "rack-1", 0, None);
        let first = plan(std::slice::from_ref(&input), true);
        assert_eq!(launches(&first), [(0, "ubuntu-latest"), (0, "rack-1")]);
        assert!(first.unassigned.is_empty());

        input.open = vec![
            open("ubuntu-latest", LaunchState::Queued),
            open("rack-1", LaunchState::Queued),
        ];
        assert_eq!(plan(&[input], true), Plan::default());
    }

    #[test]
    fn unknown_kind_is_not_tried_without_builds() {
        let input = with_kind(github(evaluations()), "rack-1", 0, None);
        assert_eq!(launches(&plan(&[input], true)), [(0, "ubuntu-latest")]);
    }

    #[tokio::test]
    async fn run_completed_without_worker_backs_off_its_kind() {
        let state = State::memory().await.unwrap();
        for external_id in ["1", "2"] {
            let launch = Launch::new("ops", external_id, "ubuntu-latest");
            state.insert_launch(&launch).await.unwrap();
            state
                .close_launch(launch.id, LaunchState::Failed)
                .await
                .unwrap();
        }

        let paused = backed_off_labels(&state, "ops", &standard_kinds())
            .await
            .unwrap();
        assert_eq!(paused, HashSet::from(["ubuntu-latest".to_string()]));
    }
}
