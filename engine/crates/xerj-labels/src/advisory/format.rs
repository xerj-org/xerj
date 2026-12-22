//! What the pipeline needs to know about one project's way of publishing advisories.

use super::freebsd::IdKey;
use super::Advisory;

/// A project's advisory format. `FreeBsd` is the only reader; another project adds its own.
pub trait AdvisoryFormat: Sync {
    /// Name of the file that holds advisory `id`.
    fn file_name(&self, id: &str) -> String;

    /// The id in a file name, or `None` when the file is not an advisory.
    fn id_of(&self, file_name: &str) -> Option<IdKey>;

    /// Parse the bytes of one advisory. Never fails: a field that cannot be read is left empty.
    fn parse(&self, id: &IdKey, bytes: &[u8]) -> Advisory;

    /// Folder of the code that gets bug records.
    fn kernel_prefix(&self) -> &str;

    /// Is this a file that changes with every advisory and says nothing about the fix?
    fn is_noise(&self, path: &str) -> bool;
}
