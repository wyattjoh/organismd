//! A Node's paged restores and their background hydration, read from
//! celld's own lines: celld 0.6.0 reports neither in `GET /state`, and logs
//! only a paged restore's start and plan, its completion, and why it
//! stopped (ADR 0001: stock celld only).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::log::{Level, celld_line};

/// The Node env key setting the hydration rate in MiB/s; `0` turns it off.
pub const HYDRATE_ENV: &str = "CELLD_LTX_HYDRATE_MBPS";

/// celld's rate when [`HYDRATE_ENV`] is unset or doesn't read.
const DEFAULT_RATE_MBPS: u64 = 16;

/// The most cells a Node keeps, dropping the earliest started: celld pages
/// only cells past `CELLD_LTX_PAGED_MIN_MB` (256 MiB by default), but an App
/// may lower that.
const MAX_CELLS: usize = 64;

/// The target celld's restore and hydration lines carry.
const TARGET: &str = "celld::ltx_repl: ";

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Hydrating,
    Complete,
    /// Restored paged with hydration off ([`HYDRATE_ENV`] `0`): the cell
    /// faults its pages in only as they are read.
    Disabled,
    /// celld gave up hydrating it, or couldn't open it to start.
    Stopped,
}

/// celld's summary of a cell that holds its whole cut.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Completed {
    pub pages: u64,
    pub faults: u64,
    pub steps: u64,
    pub elapsed_ms: u64,
}

/// One paged cell of a Node, as `GET /status` reports it.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CellHydration {
    pub cell: String,
    pub status: State,
    /// When organismd read the restore's start, in Unix milliseconds.
    pub started_at: u64,
    /// The storage objects and bytes the restore plan maps.
    pub restore_objects: u64,
    pub restore_bytes: u64,
    /// The Node's [`HYDRATE_ENV`].
    pub rate_mbps: u64,
    pub completed: Option<Completed>,
}

/// The paged cells of one Node process. A new Node, a Roll's or a crash
/// restart's, starts empty: the hydrations of the one before ended with it.
pub struct Hydration {
    rate_mbps: u64,
    cells: Mutex<BTreeMap<String, CellHydration>>,
}

impl Hydration {
    /// For a Node started with `env`, the App's own environment.
    pub fn new(env: &[(String, String)]) -> Self {
        let rate_mbps = (env.iter())
            .find(|(key, _)| key == HYDRATE_ENV)
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or(DEFAULT_RATE_MBPS);
        Self {
            rate_mbps,
            cells: Mutex::default(),
        }
    }

    /// Takes in one line of the Node's output. Only celld's own INFO and
    /// WARN lines from its replication count, never a Worker's console
    /// line, whatever it prints.
    pub fn read(&self, line: &str) {
        // Most lines aren't celld's replication: skip them without a copy.
        if !line.contains(TARGET) {
            return;
        }
        let Some((level, message, false)) = celld_line(line) else {
            return;
        };
        let Some(message) = message.strip_prefix(TARGET) else {
            return;
        };
        let fields = fields(message);
        let field = |key: &str| fields.get(key).map(String::as_str);
        let number = |key: &str| field(key).and_then(|value| value.parse::<u64>().ok());
        let Some(cell) = field("cell") else {
            return;
        };
        let mut cells = self.cells.lock().unwrap();
        match (level, field("event")) {
            (Level::Info, None) if message.starts_with("paged remote replica ") => {
                if cells.len() >= MAX_CELLS && !cells.contains_key(cell) {
                    let earliest = (cells.values())
                        .min_by_key(|cell| cell.started_at)
                        .map(|cell| cell.cell.clone());
                    cells.remove(&earliest.unwrap_or_default());
                }
                cells.insert(
                    cell.to_owned(),
                    CellHydration {
                        cell: cell.to_owned(),
                        status: match self.rate_mbps {
                            0 => State::Disabled,
                            _ => State::Hydrating,
                        },
                        started_at: now_ms(),
                        restore_objects: 0,
                        restore_bytes: 0,
                        rate_mbps: self.rate_mbps,
                        completed: None,
                    },
                );
            }
            (Level::Info, Some("restore_plan")) if field("paged") == Some("true") => {
                if let Some(entry) = cells.get_mut(cell) {
                    entry.restore_objects = number("objects").unwrap_or_default();
                    entry.restore_bytes = number("bytes").unwrap_or_default();
                }
            }
            (Level::Info, Some("paged_hydrated")) => {
                if let Some(entry) = cells.get_mut(cell) {
                    entry.status = State::Complete;
                    entry.completed = Some(Completed {
                        pages: number("pages").unwrap_or_default(),
                        faults: number("faults").unwrap_or_default(),
                        steps: number("steps").unwrap_or_default(),
                        elapsed_ms: number("elapsed_ms").unwrap_or_default(),
                    });
                }
            }
            (Level::Warn, None)
                if message.starts_with("paged hydration stopped ")
                    || message.starts_with("paged hydration could not open the cell ") =>
            {
                if let Some(entry) = cells.get_mut(cell) {
                    entry.status = State::Stopped;
                }
            }
            _ => {}
        }
    }

    /// Every paged cell, by name.
    pub fn view(&self) -> Vec<CellHydration> {
        self.cells.lock().unwrap().values().cloned().collect()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The `key=value` fields of a tracing line's message, the first of each
/// key: a string value is quoted as Rust's `Debug` writes it, anything else
/// runs to the next space. Words without a `=`, the message's own text,
/// are skipped.
fn fields(message: &str) -> BTreeMap<&str, String> {
    let mut fields = BTreeMap::new();
    let mut rest = message;
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            return fields;
        }
        let word_end = rest.find([' ', '=']).unwrap_or(rest.len());
        let (key, after) = rest.split_at(word_end);
        let Some(after) = after.strip_prefix('=') else {
            rest = after;
            continue;
        };
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => unquote(quoted),
            None => {
                let end = after.find(' ').unwrap_or(after.len());
                (after[..end].to_owned(), &after[end..])
            }
        };
        fields.entry(key).or_insert(value);
        rest = after;
    }
}

/// A `Debug`-quoted string's text up to its closing quote, unescaping `\"`
/// and `\\`, and the rest after it.
fn unquote(quoted: &str) -> (String, &str) {
    let mut value = String::new();
    let mut chars = quoted.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return (value, &quoted[at + 1..]),
            '\\' => value.extend(chars.next().map(|(_, c)| c)),
            c => value.push(c),
        }
    }
    (value, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = r#"2026-10-15T18:00:00.123456Z  INFO celld::ltx_repl: paged remote replica cell="do:shop/Filler/7f3a" from=0 to=1 chain=[0, 1] cut=42 vfs=celld-paged-3"#;
    const PLAN: &str = r#"2026-10-15T18:00:00.200000Z  INFO celld::ltx_repl: computed restore plan event="restore_plan" cell="do:shop/Filler/7f3a" epoch=0 to=1 objects=3 bytes=4200000 levels=L0:3 total_us=900 source_lookup_us=10 plan_us=20 map_us=30 download_us=0 apply_us=0 paged=true db_open_us=5"#;
    const DONE: &str = r#"2026-10-15T18:00:04.000000Z  INFO celld::ltx_repl: paged cell holds its whole cut event="paged_hydrated" cell="do:shop/Filler/7f3a" epoch=1 pages=1030 faults=12 steps=5 elapsed_ms=4100"#;
    const STOPPED: &str = r#"2026-10-15T18:00:02.000000Z  WARN celld::ltx_repl: paged hydration stopped cell="do:shop/Filler/7f3a" epoch=1 error=disk I/O error cell="other""#;

    fn env(rate: Option<&str>) -> Vec<(String, String)> {
        rate.map(|rate| (HYDRATE_ENV.to_string(), rate.to_string()))
            .into_iter()
            .collect()
    }

    fn only(hydration: &Hydration) -> CellHydration {
        let view = hydration.view();
        assert_eq!(view.len(), 1, "{view:?}");
        view[0].clone()
    }

    #[test]
    fn a_paged_restore_hydrates_until_celld_reports_its_whole_cut() {
        let hydration = Hydration::new(&env(None));
        hydration.read(START);
        hydration.read(PLAN);
        let cell = only(&hydration);
        assert_eq!(cell.cell, "do:shop/Filler/7f3a");
        assert_eq!(cell.status, State::Hydrating);
        assert!(cell.started_at > 0);
        assert_eq!((cell.restore_objects, cell.restore_bytes), (3, 4_200_000));
        assert_eq!(cell.rate_mbps, 16, "celld's default rate");
        assert_eq!(cell.completed, None);

        hydration.read(DONE);
        let done = only(&hydration);
        assert_eq!(done.status, State::Complete);
        assert_eq!(done.started_at, cell.started_at);
        assert_eq!(
            done.completed,
            Some(Completed {
                pages: 1030,
                faults: 12,
                steps: 5,
                elapsed_ms: 4100
            })
        );
    }

    #[test]
    fn a_stopped_hydration_is_stopped() {
        let hydration = Hydration::new(&env(Some("4")));
        hydration.read(START);
        hydration.read(STOPPED);
        let cell = only(&hydration);
        assert_eq!((cell.status, cell.rate_mbps), (State::Stopped, 4));

        let hydration = Hydration::new(&env(Some("4")));
        hydration.read(START);
        hydration.read(r#"2026-10-15T18:00:02.000000Z  WARN celld::ltx_repl: paged hydration could not open the cell cell="do:shop/Filler/7f3a" epoch=1 error=gone"#);
        assert_eq!(only(&hydration).status, State::Stopped);
    }

    #[test]
    fn hydration_turned_off_is_disabled() {
        let hydration = Hydration::new(&env(Some("0")));
        hydration.read(START);
        hydration.read(PLAN);
        let cell = only(&hydration);
        assert_eq!((cell.status, cell.rate_mbps), (State::Disabled, 0));
        assert_eq!(cell.restore_bytes, 4_200_000);
    }

    #[test]
    fn a_rate_celld_cannot_read_is_its_default() {
        let hydration = Hydration::new(&env(Some("fast")));
        hydration.read(START);
        assert_eq!(only(&hydration).rate_mbps, 16);
    }

    #[test]
    fn a_cloned_restore_or_a_worker_s_line_is_no_paged_cell() {
        let hydration = Hydration::new(&env(None));
        hydration.read(&PLAN.replace("paged=true", "paged=false"));
        hydration.read(
            r#"2026-10-15T18:00:00.123456Z  INFO cell_console: celld::ltx_repl: paged remote replica cell="fake""#,
        );
        hydration.read(&START.replace("celld::ltx_repl", "celld::other"));
        hydration.read(&DONE.replace("INFO", "DEBUG"));
        assert_eq!(hydration.view(), vec![]);
        // A completion or stop for a cell it never saw restore is ignored.
        hydration.read(DONE);
        hydration.read(STOPPED);
        assert_eq!(hydration.view(), vec![]);
    }

    #[test]
    fn a_cell_restored_again_starts_over() {
        let hydration = Hydration::new(&env(None));
        hydration.read(START);
        hydration.read(DONE);
        hydration.read(START);
        let cell = only(&hydration);
        assert_eq!((cell.status, cell.completed), (State::Hydrating, None));
    }

    #[test]
    fn a_node_keeps_its_latest_cells() {
        let hydration = Hydration::new(&env(None));
        for n in 0..=MAX_CELLS {
            hydration.read(&START.replace("7f3a", &format!("{n:04}")));
        }
        let view = hydration.view();
        assert_eq!(view.len(), MAX_CELLS);
        assert!(
            view.iter()
                .any(|cell| cell.cell.ends_with(&format!("{MAX_CELLS:04}")))
        );
    }
}
