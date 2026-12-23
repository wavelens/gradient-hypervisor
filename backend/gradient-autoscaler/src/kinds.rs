use serde::{Deserialize, Serialize};

const BUILTIN_SYSTEM: &str = "builtin";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub systems: Vec<String>,
    pub features: Vec<String>,
    pub max_jobs: u32,
    pub ram_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind {
    pub label: String,
    pub cost: u32,
    pub profile: Option<Profile>,
}

impl Profile {
    pub fn new(system: &str, features: &[&str], max_jobs: u32, ram_mb: Option<u64>) -> Profile {
        Profile {
            systems: vec![system.to_owned()],
            features: features.iter().map(|f| (*f).to_owned()).collect(),
            max_jobs,
            ram_mb,
        }
    }

    pub fn runs_linux(&self) -> bool {
        self.systems.iter().any(|system| system.ends_with("-linux"))
    }
}

pub fn apply_learned(kinds: &mut [Kind], label: &str, profile: Profile) {
    if let Some(kind) = kinds.iter_mut().find(|kind| kind.label == label) {
        kind.profile = Some(profile);
    }
}

pub fn covers(profile: &Profile, system: &str, required: &[String]) -> bool {
    (system == BUILTIN_SYSTEM || profile.systems.iter().any(|s| s == system))
        && required
            .iter()
            .all(|feature| profile.features.contains(feature))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::kinds::standard_kinds;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn covers_requires_all_features() {
        let profile = Profile::new(
            "aarch64-linux",
            &["big-parallel", "nixos-test"],
            4,
            Some(16384),
        );
        assert!(covers(
            &profile,
            "aarch64-linux",
            &strings(&["big-parallel"])
        ));
        assert!(!covers(
            &profile,
            "aarch64-linux",
            &strings(&["big-parallel", "kvm"])
        ));
        assert!(!covers(&profile, "x86_64-linux", &[]));
        assert!(covers(&profile, "builtin", &[]));
    }

    #[test]
    fn learned_profile_replaces_default() {
        let mut kinds = standard_kinds();
        let learned = Profile::new("x86_64-linux", &["kvm"], 2, Some(8192));
        apply_learned(&mut kinds, "ubuntu-latest", learned.clone());
        assert_eq!(kinds[0].profile, Some(learned));
    }
}
