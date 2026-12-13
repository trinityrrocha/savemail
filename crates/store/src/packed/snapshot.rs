//! Export one native mailbox from a single read transaction. The original stays open for mail.

use std::path::Path;

use redb::{Key, ReadTransaction, TableDefinition, TableError, Value, WriteTransaction};

use super::*;

fn copy_table<K: Key + 'static, V: Value + 'static>(
    source: &ReadTransaction,
    copy: &WriteTransaction,
    definition: TableDefinition<'_, K, V>,
) -> io::Result<()> {
    let table = match source.open_table(definition) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(error) => return Err(disk(error)),
    };
    let mut output = copy.open_table(definition).map_err(disk)?;
    for entry in table.iter().map_err(disk)? {
        let (key, value) = entry.map_err(disk)?;
        output.insert(key.value(), value.value()).map_err(disk)?;
    }
    Ok(())
}

impl crate::Store {
    /// Write a recoverable `.mailcraft` file at a new path. Call on a backup worker thread.
    pub fn snapshot_mailbox(&self, account: &str, path: &Path) -> io::Result<()> {
        let Some((packs, account)) = self.in_data_file(account) else {
            return Err(io::Error::other("a mailbox backup requires the native data store"));
        };
        let source = packs.db(&account, false)?.ok_or_else(|| io::Error::other("this account has no data file yet"))?;
        let read = source.begin_read().map_err(disk)?;
        std::fs::File::create_new(path)?;
        let result = (|| {
            let copy = Database::create(path).map_err(disk)?;
            let write = copy.begin_write().map_err(disk)?;
            copy_table(&read, &write, FILES)?;
            copy_table(&read, &write, PIECES)?;
            copy_table(&read, &write, META)?;
            write.open_table(META).map_err(disk)?.remove(OWNER).map_err(disk)?;
            write.commit().map_err(disk)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }
}
