//! What there is to say of an import before it writes anything.

use super::history::{Recorded, Tracking, is_migrations, lacking};
use super::{Live, Options, is_temporary, named};
use crate::client::d1::dump::{Dump, Object};

const MB: u64 = 1024 * 1024;

/// About the Ceiling, in MB, that an Instance needs to import a database of
/// `bytes`, `index_bytes` of them in indexes, or nothing for one so small that
/// any will do.
fn needed_mb(bytes: u64, index_bytes: u64) -> Option<u64> {
    /// What the runtime and the App's code take beside the database.
    const RUNTIME_MB: u64 = 128;
    const NEGLIGIBLE_BYTES: u64 = 8 * MB;
    /// The swap builds the indexes in one transaction, which workerd holds in
    /// memory until the bucket has it. Measured: 5 to 6 times their size.
    const SWAP_COPIES: u64 = 6;

    (bytes > NEGLIGIBLE_BYTES)
        .then(|| RUNTIME_MB + (bytes + SWAP_COPIES * index_bytes).div_ceil(MB))
}

/// All that was read of the dump and the App.
pub(super) struct Known<'a> {
    pub app: &'a str,
    pub dump: &'a Dump,
    pub live: &'a Live,
    /// How many rows each of the live tables holds.
    pub rows: &'a [u64],
    pub recorded: &'a Recorded,
    pub tracking: &'a Tracking,
    /// The Instance's Ceiling, if it has one.
    pub ceiling_mb: Option<u64>,
}

impl Known<'_> {
    /// The live tables and their rows.
    fn live(&self) -> impl Iterator<Item = (&String, u64)> {
        self.live.tables.iter().zip(self.rows.iter().copied())
    }

    fn is_dumped(&self, live: &str) -> bool {
        let mut tables = self.dump.tables().iter();
        tables.any(|table| table.name.eq_ignore_ascii_case(live))
    }

    /// Each table of either side, with its rows.
    pub fn table(&self) -> String {
        let absent = || "-".to_string();
        let dumped = self.dump.tables().iter().map(|table| {
            let mut live = self.live();
            let live = live.find(|(live, _)| live.eq_ignore_ascii_case(&table.name));
            let live = live.map_or_else(absent, |(_, rows)| rows.to_string());
            [format!("{:?}", table.name), table.rows.to_string(), live]
        });
        let missing = (self.live())
            .filter(|(table, _)| !self.is_dumped(table))
            .map(|(table, rows)| [format!("{table:?}"), absent(), rows.to_string()]);
        let header = ["TABLE", "DUMP ROWS", "LIVE ROWS"].map(String::from);
        let rows: Vec<_> = [header].into_iter().chain(dumped).chain(missing).collect();
        crate::client::table(&rows)
    }
}

pub(super) enum Finding {
    /// Why D1 or an import can't take the dump, or the App's database.
    Unsupported(String),
    /// The dump has no rows but those of migration histories.
    NoRows,
    /// Live tables that hold rows, and how many.
    Filled(Vec<(String, u64)>),
    /// Live tables that the dump doesn't hold.
    Dropped(Vec<String>),
    /// Migrations that the App applied and the dump's history lacks.
    Missing(Vec<String>),
    /// The App's migrations, when the dump has no history at all.
    NoHistory(Vec<String>),
    /// The App's tracking table, which the dump holds in no known form.
    Unrecognized(String),
    /// The dump's tables that have the name of another Worker's tracking table.
    LeftOut(Vec<String>),
    /// Migrations that only the dump's history has.
    Unknown(Vec<String>),
    /// The database may not fit the Instance's Ceiling.
    TooLarge {
        app: String,
        ceiling_mb: u64,
        needed_mb: u64,
    },
    /// The Instance has no Ceiling to compare with.
    NoCeiling,
}

/// What a finding means for an import.
pub(super) enum Verdict {
    Refuse(String),
    Warn(String),
}

impl Finding {
    /// A flag that passes a refusal has the import say what follows instead.
    pub fn verdict(&self, options: &Options) -> Verdict {
        use Verdict::{Refuse, Warn};

        match self {
            Self::Unsupported(why) => Refuse(why.clone()),
            Self::NoRows => Refuse(
                "the dump holds no rows, migration histories aside, so an import would only empty the database"
                    .into(),
            ),
            Self::Filled(tables) => {
                let tables: Vec<_> = (tables.iter())
                    .map(|(table, rows)| {
                        let s = if *rows == 1 { "" } else { "s" };
                        format!("{table:?} ({rows} row{s})")
                    })
                    .collect();
                let tables = tables.join(", ");
                match options.replace {
                    true => Warn(format!("the import deletes the rows that the database holds: {tables}")),
                    false => Refuse(format!(
                        "the database holds rows already: {tables}; to delete them, import with --replace"
                    )),
                }
            }
            Self::Dropped(tables) => {
                let tables = named(tables);
                match options.drop_missing {
                    true => Warn(format!("the dump lacks {tables}, which the import drops")),
                    false => Refuse(format!(
                        "the dump lacks {tables}, which the database has; to drop what it lacks, import with --drop-missing"
                    )),
                }
            }
            Self::Missing(names) => Refuse(format!(
                "the dump lacks migrations that the App has applied: {}; migrate the Cloudflare database and export it again",
                names.join(", ")
            )),
            Self::NoHistory(names) => {
                let names = names.join(", ");
                match options.assume_migrated {
                    true => Warn(format!(
                        "the dump holds no known migration history; the App's stays, and later deploys take these as applied: {names}"
                    )),
                    false => Refuse(format!(
                        "the dump holds no known migration history, and the App has applied {names}; if the dump's schema includes these, import it with --assume-migrated"
                    )),
                }
            }
            Self::Unrecognized(table) => Warn(format!(
                "the dump's table {table:?} is no known migration history, and is not imported, since the App tracks its migrations under that name"
            )),
            Self::LeftOut(tables) => Warn(format!(
                "the dump's {} not imported, since a Worker of the App tracks its migrations under that name",
                match &tables[..] {
                    [_] => format!("{} is", named(tables)),
                    _ => format!("{} are", named(tables)),
                }
            )),
            Self::Unknown(names) => Warn(format!(
                "the dump has migrations that the App has not applied, which later deploys skip: {}",
                names.join(", ")
            )),
            Self::TooLarge {
                app,
                ceiling_mb,
                needed_mb,
            } => {
                // A round number above it, to suggest.
                let limit_mb = needed_mb.next_multiple_of(64);
                let needs = format!(
                    "with this dump the App needs about {needed_mb} MB of memory, and its Ceiling, which is its own limit or its automatic share, is {ceiling_mb} MB"
                );
                match options.force {
                    true => Warn(format!(
                        "{needs}, so its Instance may be killed and restarted during the import or later"
                    )),
                    false => Refuse(format!(
                        "{needs}; raise it with `organismctl app update {app} --memory-mb {limit_mb}`, or import anyway with --force"
                    )),
                }
            }
            Self::NoCeiling => Warn(
                "the App's Instance has no memory Ceiling, so whether the dump fits its memory is not checked"
                    .into(),
            ),
        }
    }
}

/// What the dump can't create, since the App's tracking table stays and has an
/// index or a trigger of that name.
fn clashes(known: &Known<'_>) -> Vec<String> {
    let Known { dump, live, .. } = known;
    let names = |objects: &[Object]| -> Vec<String> {
        objects.iter().map(|object| object.name.clone()).collect()
    };
    let tables = dump.tables().iter().map(|table| table.name.clone());
    let relations = tables
        .chain(names(dump.views()))
        .chain(names(dump.indexes()));
    let taken = |kept: &[String], name: &String| {
        let mut kept = kept.iter();
        kept.any(|kept| kept.eq_ignore_ascii_case(name))
    };
    let relations = relations.filter(|name| taken(&live.kept_indexes, name));
    let triggers = names(dump.triggers()).into_iter();
    let triggers = triggers.filter(|name| taken(&live.kept_triggers, name));
    (relations.chain(triggers))
        .map(|name| {
            format!(
                "the dump's {name:?} has the name of an index or trigger on the App's {}, which the import keeps",
                named(&known.tracking.declared)
            )
        })
        .collect()
}

/// All there is to say of what was read.
pub(super) fn findings(known: &Known<'_>) -> anyhow::Result<Vec<Finding>> {
    let Known {
        dump,
        recorded,
        tracking,
        ..
    } = known;
    let tables = dump.tables().iter().map(|table| ("table", &table.name));
    let views = dump.views().iter().map(|view| ("view", &view.name));
    let indexes = dump.indexes().iter().map(|index| ("index", &index.name));
    let temporary = (tables.chain(views).chain(indexes))
        .filter(|(_, name)| is_temporary(name))
        .map(|(kind, name)| {
            format!("the dump holds {kind} {name:?}, a name that imports use for themselves")
        });
    let unsupported = (dump.problems().iter().cloned())
        .chain(temporary)
        .chain(clashes(known))
        .chain(tracking.unclear.clone())
        .chain(known.live.shadow.clone());
    let no_rows = (dump.tables().iter()).all(|table| table.rows == 0 || is_migrations(&table.name));
    let filled: Vec<_> = (known.live())
        .filter(|(table, rows)| *rows > 0 && !is_migrations(table))
        .map(|(table, rows)| (table.clone(), rows))
        .collect();
    let dropped = (known.live())
        .filter(|(table, _)| !known.is_dumped(table))
        .map(|(table, _)| table.clone());
    let (missing, no_history) = match recorded.names.is_empty() {
        true => (Vec::new(), tracking.names.clone()),
        false => (lacking(&recorded.names, &tracking.names), Vec::new()),
    };
    // There is nothing to compare with while the App's history isn't known.
    let known_history = tracking.unclear.is_none();
    let unrecognized = (recorded.unrecognized && known_history).then(|| tracking.table.clone());
    let mut left_out = Vec::new();
    for table in tracking.elsewhere() {
        if !dump.layout(table)?.is_empty() {
            left_out.push(table.clone());
        }
    }
    let unknown = match known_history {
        true => lacking(&tracking.names, &recorded.names),
        false => Vec::new(),
    };
    let memory = match known.ceiling_mb {
        None => Some(Finding::NoCeiling),
        Some(ceiling_mb) => needed_mb(dump.bytes()?, dump.index_bytes()?)
            .filter(|needed_mb| *needed_mb > ceiling_mb)
            .map(|needed_mb| Finding::TooLarge {
                app: known.app.to_owned(),
                ceiling_mb,
                needed_mb,
            }),
    };
    let some = |names: Vec<String>, finding: fn(Vec<String>) -> Finding| {
        (!names.is_empty()).then(|| finding(names))
    };
    let rest = [
        no_rows.then_some(Finding::NoRows),
        (!filled.is_empty()).then_some(Finding::Filled(filled)),
        some(dropped.collect(), Finding::Dropped),
        some(missing, Finding::Missing),
        some(no_history, Finding::NoHistory),
        unrecognized.map(Finding::Unrecognized),
        some(left_out, Finding::LeftOut),
        some(unknown, Finding::Unknown),
        memory,
    ];
    Ok((unsupported.map(Finding::Unsupported))
        .chain(rest.into_iter().flatten())
        .collect())
}
