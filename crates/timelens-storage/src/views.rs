//! Domain views of the one open dataset. `Storage` holds the connection; each
//! view groups the operations of one area, so callers reach them as
//! `storage.snapshots().store(..)` instead of through one flat type.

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
}

view!(
    /// Accepting collector event batches.
    Ingest,
    ingest
);
view!(
    /// Reading recorded activity: timelines, coverage and application icons.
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
    Backup,
    backup
);
