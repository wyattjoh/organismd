//! Splitting the host's budget between Apps (ADR 0002), so no Node assumes
//! it owns the whole machine. An explicit limit is per Node and comes off
//! the budget first; each App without one gets an even share of what is
//! left, divided between its Nodes.

use serde::Serialize;

use crate::app::App;
use crate::config::Budget;

/// What each of one App's Nodes may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resources {
    pub memory_mb: u64,
    pub placement_weight: u64,
}

struct Dimension {
    what: &'static str,
    budget: u64,
    limit: fn(&App) -> Option<u64>,
}

fn dimensions(budget: &Budget) -> [Dimension; 2] {
    [
        Dimension {
            what: "memory (MB)",
            budget: budget.memory_mb,
            limit: |app| app.memory_mb,
        },
        Dimension {
            what: "placement weight",
            budget: budget.placement_weight,
            limit: |app| app.placement_weight,
        },
    ]
}

/// The share of each of `app`'s Nodes, where `apps` is every App the host
/// runs, `app` among them. Fails when an App without a limit would be left
/// nothing.
pub fn of(budget: &Budget, apps: &[&App], app: &App) -> Result<Resources, String> {
    let [memory, weight] = dimensions(budget);
    Ok(Resources {
        memory_mb: memory.share(apps, app)?,
        placement_weight: weight.share(apps, app)?,
    })
}

/// Refuses a set of Apps whose explicit limits exceed the host budget, or
/// that leaves an App without a limit nothing.
pub fn check(budget: &Budget, apps: &[&App]) -> Result<(), String> {
    for dimension in dimensions(budget) {
        let explicit = dimension.explicit(apps);
        if explicit > dimension.budget {
            return Err(format!(
                "the Apps' explicit {} limits total {explicit}, more than the host budget of {}",
                dimension.what, dimension.budget
            ));
        }
    }
    apps.iter()
        .try_for_each(|app| of(budget, apps, app).map(|_| ()))
}

impl Dimension {
    /// The explicit limits of every Node together.
    fn explicit(&self, apps: &[&App]) -> u64 {
        apps.iter()
            .filter_map(|app| (self.limit)(app).map(|limit| limit.saturating_mul(app.nodes as u64)))
            .fold(0, u64::saturating_add)
    }

    fn share(&self, apps: &[&App], app: &App) -> Result<u64, String> {
        if let Some(limit) = (self.limit)(app) {
            return Ok(limit);
        }
        let unlimited = apps
            .iter()
            .filter(|app| (self.limit)(app).is_none())
            .count()
            .max(1) as u64;
        let left = self.budget.saturating_sub(self.explicit(apps));
        match left / unlimited / app.nodes.max(1) as u64 {
            0 => Err(format!(
                "the host budget leaves App {} no {} per Node; lower another App's limit, give this App its own, or raise the budget",
                app.name, self.what
            )),
            share => Ok(share),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, nodes: usize, memory_mb: Option<u64>, weight: Option<u64>) -> App {
        App {
            name: name.to_string(),
            hosts: vec![format!("{name}.test")],
            nodes,
            memory_mb,
            placement_weight: weight,
            env: Default::default(),
            tailscale: None,
            owner: None,
        }
    }

    const BUDGET: Budget = Budget {
        memory_mb: 4096,
        placement_weight: 8,
    };

    #[test]
    fn explicit_limits_come_first_and_the_rest_is_shared_evenly() {
        let pinned = app("pinned", 2, Some(512), Some(1));
        let one = app("one", 1, None, None);
        let two = app("two", 2, None, None);
        let apps = [&pinned, &one, &two];
        assert!(check(&BUDGET, &apps).is_ok());
        let share = |app| of(&BUDGET, &apps, app).unwrap();
        assert_eq!(
            share(&pinned),
            Resources {
                memory_mb: 512,
                placement_weight: 1
            }
        );
        // 4096 - 2 * 512 = 3072 over two Apps; 8 - 2 over two Apps.
        assert_eq!(
            share(&one),
            Resources {
                memory_mb: 1536,
                placement_weight: 3
            }
        );
        assert_eq!(
            share(&two),
            Resources {
                memory_mb: 768,
                placement_weight: 1
            }
        );
    }

    #[test]
    fn refuses_explicit_limits_over_the_budget() {
        let big = app("big", 2, Some(2049), None);
        let error = check(&BUDGET, &[&big]).unwrap_err();
        assert!(error.contains("memory"), "{error}");
        let heavy = app("heavy", 1, None, Some(9));
        assert!(check(&BUDGET, &[&heavy]).is_err());
    }

    #[test]
    fn refuses_to_leave_an_app_nothing() {
        let all = app("all", 1, Some(4096), None);
        let starved = app("starved", 1, None, None);
        assert!(check(&BUDGET, &[&all]).is_ok());
        let error = check(&BUDGET, &[&all, &starved]).unwrap_err();
        assert!(error.contains("App starved"), "{error}");
    }
}
