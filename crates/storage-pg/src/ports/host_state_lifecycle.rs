//! Transaction-bound inverse and snapshot callbacks for host-owned state.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::StorageError;
use proxiima_core::owner_inverse::OwnerExportRecord;
use proxiima_core::spiice::ExportRule;
use proxiima_core::storage_ports::{
    HostStateEraseReceipt, HostStateEraseRequest, HostStateExportReceipt, HostStateExportRequest,
    HostStateParticipantId, StateSurfaceName,
};
use sqlx::{Postgres, Transaction};

/// Registered on the same host participant that owns lifecycle-managed
/// surfaces. Both methods are required: a participant cannot declare a
/// managed surface while leaving one inverse unimplemented.
///
/// Callbacks run inside Proxiima's existing transaction/snapshot. They may
/// execute transaction-local SQL only; they must not perform external
/// effects or wait for external operations. Rollback covers only the transaction.
/// During whole-owner erase, the callback runs with the owner fence and the
/// export/erase fence held, so waiting on an external operation stalls the owner's writers.
/// This boundary is not a SQL sandbox: a trusted implementation can still use
/// temporary tables, functions, advisory locks, or out-of-band connections.
#[async_trait::async_trait]
pub trait PgHostStateLifecyclePort: Send + Sync {
    /// Must equal the participant ID captured from the actual registered
    /// `PgHostStateParticipant`.
    fn participant_id(&self) -> HostStateParticipantId;

    /// Exact host-owned lifecycle tables; boot checks the full set against
    /// the frozen spiice contracts before constructing an engine.
    fn declared_tables(&self) -> &'static [StateSurfaceName];

    /// Remove or scrub exactly the requested scope on the core erase
    /// transaction and return one count row for every declared lifecycle
    /// table, including zeroes and retained tables.
    async fn erase(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: HostStateEraseRequest,
    ) -> Result<HostStateEraseReceipt, StorageError>;

    /// Read every included table from the active whole-owner export
    /// snapshot in deterministic declared key order and stream it into `sink`:
    /// for each included table, [`HostStateExportSink::begin_table`], one
    /// [`HostStateTableWriter::write_row`] per row, then
    /// [`HostStateTableWriter::finish`] — also for a table with no rows.
    /// Return the included tables in the receipt, each once.
    async fn export(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: HostStateExportRequest,
        sink: &mut HostStateExportSink<'_>,
    ) -> Result<HostStateExportReceipt, StorageError>;
}

/// The owner export stream as a host lifecycle callback sees it.
///
/// It accepts rows only for a table the owner export includes, checks each
/// row against that table's export rule as it arrives, and writes it to the
/// export stream at once, so a callback holds no more than the row it is
/// writing. Storage builds it; a callback only borrows it.
pub struct HostStateExportSink<'a> {
    out: &'a mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    rules: BTreeMap<StateSurfaceName, ExportRule>,
    begun: BTreeSet<StateSurfaceName>,
    finished: Vec<StateSurfaceName>,
    counts: BTreeMap<String, usize>,
    failed: Option<String>,
}

impl std::fmt::Debug for HostStateExportSink<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostStateExportSink")
            .field("rules", &self.rules)
            .field("begun", &self.begun)
            .field("finished", &self.finished)
            .field("counts", &self.counts)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl<'a> HostStateExportSink<'a> {
    pub(crate) fn new(
        out: &'a mut (dyn tokio::io::AsyncWrite + Send + Unpin),
        rules: impl IntoIterator<Item = (StateSurfaceName, ExportRule)>,
    ) -> Self {
        Self {
            out,
            rules: rules.into_iter().collect(),
            begun: BTreeSet::new(),
            finished: Vec::new(),
            counts: BTreeMap::new(),
            failed: None,
        }
    }

    pub(crate) fn check_clean(&self) -> Result<(), StorageError> {
        if let Some(reason) = &self.failed {
            return Err(StorageError::Internal(reason.clone()));
        }
        Ok(())
    }

    fn latch_failure(&mut self, err: StorageError) -> StorageError {
        if self.failed.is_none() {
            self.failed = Some(err.to_string());
        }
        err
    }

    async fn write_checked(&mut self, record: &OwnerExportRecord) -> Result<(), StorageError> {
        self.check_clean()?;
        // Pre-latch before awaiting so a cancelled future mid-line leaves the
        // sink poisoned and cannot produce a completion trailer.
        self.failed = Some("host lifecycle export write cancelled mid-record".into());
        match crate::verbs::owner_export::write_record(&mut *self.out, record).await {
            Ok(()) => {
                self.failed = None;
                Ok(())
            }
            Err(err) => {
                self.failed = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Start streaming `table`.
    ///
    /// # Errors
    ///
    /// Refuses a table the owner export does not include, one whose export
    /// rule carries no rows, one already begun, or any table after a prior
    /// sink or validation failure.
    pub fn begin_table(
        &mut self,
        table: StateSurfaceName,
    ) -> Result<HostStateTableWriter<'_, 'a>, StorageError> {
        self.check_clean()?;
        let Some(rule) = self.rules.get(&table).copied() else {
            return Err(self.latch_failure(StorageError::Internal(format!(
                "host lifecycle export wrote foreign table {}",
                table.as_str()
            ))));
        };
        if !rule.carries_rows() {
            return Err(self.latch_failure(StorageError::Internal(format!(
                "host lifecycle table {} carries no rows in the owner export",
                table.as_str()
            ))));
        }
        if !self.begun.insert(table) {
            return Err(self.latch_failure(StorageError::Internal(format!(
                "host lifecycle export wrote table {} twice",
                table.as_str()
            ))));
        }
        Ok(HostStateTableWriter {
            sink: self,
            table,
            rule,
            rows: 0,
        })
    }

    /// The tables finished so far, in the order they finished.
    #[must_use]
    pub fn finished_tables(&self) -> &[StateSurfaceName] {
        &self.finished
    }

    pub(crate) fn into_counts(self) -> BTreeMap<String, usize> {
        self.counts
    }
}

/// One table's rows on their way into the owner export stream.
///
/// A table counts as exported only once [`Self::finish`] ran; a writer
/// dropped before that leaves the table unfinished and the export fails.
#[derive(Debug)]
pub struct HostStateTableWriter<'s, 'a> {
    sink: &'s mut HostStateExportSink<'a>,
    table: StateSurfaceName,
    rule: ExportRule,
    rows: usize,
}

impl HostStateTableWriter<'_, '_> {
    /// Check `row` against the table's export rule and stream it.
    ///
    /// # Errors
    ///
    /// Refuses a row that is not a JSON object or whose fields differ from
    /// the table's allowlist, fails when the stream cannot be written, and
    /// refuses any write after a prior sink or validation failure.
    pub async fn write_row(&mut self, row: &serde_json::Value) -> Result<(), StorageError> {
        self.sink.check_clean()?;
        let table = self.table.as_str();
        let Some(object) = row.as_object() else {
            return Err(self.sink.latch_failure(StorageError::Internal(format!(
                "host lifecycle export row for {table} is not a JSON object"
            ))));
        };
        if let ExportRule::Allowlist(fields) = self.rule
            && (object.len() != fields.len()
                || fields.iter().any(|field| !object.contains_key(*field)))
        {
            return Err(self.sink.latch_failure(StorageError::Internal(format!(
                "host lifecycle export row for {table} differs from its field allowlist"
            ))));
        }
        let record = OwnerExportRecord::Row {
            table: table.to_owned(),
            row: row.clone(),
        };
        self.sink.write_checked(&record).await?;
        self.rows += 1;
        Ok(())
    }

    /// Close the table; a table with no rows streams its empty marker.
    ///
    /// # Errors
    ///
    /// Fails when the stream cannot be written or after a prior sink or
    /// validation failure.
    pub async fn finish(self) -> Result<(), StorageError> {
        self.sink.check_clean()?;
        let table = self.table.as_str().to_owned();
        if self.rows == 0 {
            let record = OwnerExportRecord::EmptySurface {
                table: table.clone(),
            };
            self.sink.write_checked(&record).await?;
        }
        self.sink.finished.push(self.table);
        self.sink.counts.insert(table, self.rows);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use proxiima_core::spiice::ExportRule;
    use proxiima_core::storage_ports::StateSurfaceName;
    use serde_json::json;

    use super::HostStateExportSink;

    /// Writes a short prefix on its first poll, then stalls forever so the
    /// caller can drop the future mid-line.
    struct HalfLineStallSink {
        bytes: Vec<u8>,
        stalled: bool,
    }

    impl tokio::io::AsyncWrite for HalfLineStallSink {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if !self.stalled {
                self.stalled = true;
                let prefix = buf.len().min(8);
                self.bytes.extend_from_slice(&buf[..prefix]);
                return Poll::Ready(Ok(prefix));
            }
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_cancelled_host_row_write_poisons_the_sink() {
        let table = StateSurfaceName::new("proxiima_core.test_cancel_host_table");
        let mut out = HalfLineStallSink {
            bytes: Vec::new(),
            stalled: false,
        };
        let mut sink = HostStateExportSink::new(&mut out, [(table, ExportRule::Rows)]);
        let mut writer = sink.begin_table(table).expect("table opens");
        let row = json!({"id": 1});
        {
            let mut write = std::pin::pin!(writer.write_row(&row));
            let waker = std::task::Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(matches!(write.as_mut().poll(&mut cx), Poll::Pending));
        }
        assert!(
            writer.finish().await.is_err(),
            "finish refuses after a cancelled mid-record write"
        );
        assert!(
            sink.check_clean().is_err(),
            "check_clean refuses completion after a cancelled mid-record write"
        );
        assert!(!out.bytes.is_empty());
    }
}
