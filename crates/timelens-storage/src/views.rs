//! Domain views of the one open dataset. `Storage` holds the connection; each
//! view groups the operations of one area, so callers reach them as
//! `storage.snapshots().store(..)` instead of through one flat type.
//!
//! `Storage` itself keeps only what belongs to the dataset as a whole:
//! opening it, where it lives and moving it, its versions, health and
//! quarantine, and the associated functions that work on a folder before
//! any dataset is open (restore preparation, recovery, relocation checks).

use super::Storage;

macro_rules! view {
    ($(#[$doc:meta])* $name:ident, $accessor:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy)]
        pub struct $name<'a> {
            pub(crate) storage: &'a Storage,
        }

        impl Storage {
            $(#[$doc])*
            pub fn $accessor(&self) -> $name<'_> {
                $name { storage: self }
            }
        }
    };
    // A view whose operations need the connection mutably (serializing a
    // database borrows it exclusively), so it borrows `Storage` exclusively too.
    ($(#[$doc:meta])* mut $name:ident, $accessor:ident) => {
        $(#[$doc])*
        pub struct $name<'a> {
            pub(crate) storage: &'a mut Storage,
        }

        impl Storage {
            $(#[$doc])*
            pub fn $accessor(&mut self) -> $name<'_> {
                $name { storage: self }
            }
        }
    };
}

view!(
    /// Accepting collector event batches.
    Ingest,
    ingest
);
view!(
    /// Reading recorded activity: timelines, system intervals, coverage and application icons.
    Timeline,
    timeline
);
view!(
    /// The snapshot policy, exclusions, and storing, listing and deleting images.
    Snapshots,
    snapshots
);
view!(
    /// Portable backups, restoring from one, and exporting a range.
    mut Backup,
    backup
);
view!(
    /// Recorded input counts: per-minute totals and key frequencies.
    Input,
    input
);
view!(
    /// Known applications, merging them and deleting their history.
    Applications,
    applications
);
view!(
    /// Application categories, their folders and the focus spans trends read.
    Categories,
    categories
);
view!(
    /// What the collector is allowed to record.
    Collection,
    collection
);
view!(
    /// Retention, integrity checks, clearing all data and freeing memory.
    Maintenance,
    maintenance
);
