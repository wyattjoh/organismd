//! Split the host's memory budget between Apps (ADR 0026). Explicit limits
//! come off the budget first; other Apps get an even share of what is left.

use crate::app::App;
use crate::config::Budget;

fn explicit_mb(apps: &[&App]) -> u128 {
    apps.iter()
        .filter_map(|app| app.memory_mb)
        .map(u128::from)
        .sum()
}

/// The Ceiling at Instance launch. Both Instances of a Roll take their own
/// full Ceiling; the proposed App replaces its live settings in the budget.
pub fn ceiling_mb(budget: &Budget, apps: &[&App], app: &App) -> Result<u64, String> {
    if let Some(limit) = app.memory_mb {
        return Ok(limit);
    }
    let peers = apps.iter().filter(|peer| peer.name != app.name);
    let automatic = 1 + peers
        .clone()
        .filter(|peer| peer.memory_mb.is_none())
        .count() as u64;
    let explicit = peers
        .filter_map(|peer| peer.memory_mb)
        .map(u128::from)
        .sum();
    let left = u128::from(budget.memory_mb).saturating_sub(explicit) as u64;
    match left / automatic {
        0 => Err(format!(
            "the host budget leaves App {} no memory (MB); lower another App's limit, give this App its own, or raise the budget",
            app.name
        )),
        share => Ok(share),
    }
}

pub fn check(budget: &Budget, apps: &[&App]) -> Result<(), String> {
    let explicit = explicit_mb(apps);
    if explicit > u128::from(budget.memory_mb) {
        return Err(format!(
            "the Apps' explicit memory (MB) limits total {explicit}, more than the host budget of {}",
            budget.memory_mb
        ));
    }
    apps.iter()
        .try_for_each(|app| ceiling_mb(budget, apps, app).map(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, memory_mb: Option<u64>, weight: Option<u64>) -> App {
        App {
            protect: false,
            storage_warn_at_mb: None,
            name: name.to_string(),
            memory_mb,
            record_requests: true,
            placement_weight: weight,
            env: Default::default(),
            tailscale: None,
            public: None,
            worker_services: Vec::new(),
            owner: None,
        }
    }

    const BUDGET: Budget = Budget { memory_mb: 4096 };

    #[test]
    fn legacy_weights_neither_limit_admission_nor_change_a_ceiling() {
        let pinned = app("pinned", Some(1024), Some(u64::MAX));
        let first = app("first", None, Some(7));
        let second = app("second", None, None);
        let apps = [&pinned, &first, &second];
        assert!(check(&BUDGET, &apps).is_ok());
        assert_eq!(ceiling_mb(&BUDGET, &apps, &pinned).unwrap(), 1024);
        assert_eq!(ceiling_mb(&BUDGET, &apps, &first).unwrap(), 1536);
        assert_eq!(ceiling_mb(&BUDGET, &apps, &second).unwrap(), 1536);
    }

    #[test]
    fn clearing_an_explicit_ceiling_counts_the_app_as_automatic_once() {
        let reserved = app("reserved", Some(1792), None);
        let old = app("probe", Some(192), None);
        let automatic = app("probe", None, None);
        let budget = Budget { memory_mb: 2048 };
        assert_eq!(
            ceiling_mb(&budget, &[&reserved, &old], &automatic).unwrap(),
            256
        );
    }

    #[test]
    fn refuses_explicit_limits_over_the_budget() {
        let big = app("big", Some(4097), None);
        let error = check(&BUDGET, &[&big]).unwrap_err();
        assert!(error.contains("memory"), "{error}");
    }

    #[test]
    fn refuses_to_leave_an_app_nothing() {
        let all = app("all", Some(4096), None);
        let starved = app("starved", None, None);
        assert!(check(&BUDGET, &[&all]).is_ok());
        let error = check(&BUDGET, &[&all, &starved]).unwrap_err();
        assert!(error.contains("App starved"), "{error}");
    }
}
