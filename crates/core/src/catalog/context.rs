use crate::engine::row_reader::series_named;
use crate::{GoalHandle, GoalId, MemoryId, MemoryKind, SeriesHandle, ToolCtx, ToolError};

#[allow(clippy::unused_self)]
impl ToolCtx {
    /// Parse a bare memory UUID. Kind and visibility are checked by the engine.
    ///
    /// # Errors
    ///
    /// Returns invalid input for any other spelling.
    pub fn resolve_memory(&self, raw: &str) -> Result<MemoryId, ToolError> {
        super::ids::parse_wire_uuid(raw).map(MemoryId::new)
    }

    /// Parse a bare Goal UUID; the Goal operation resolves its stored row.
    ///
    /// # Errors
    ///
    /// Returns invalid input for any other spelling.
    pub fn resolve_goal(&self, raw: &str) -> Result<GoalId, ToolError> {
        super::ids::parse_wire_uuid(raw).map(GoalId::new)
    }

    /// The Goal series `raw` names, by its own UUID or by that of any version
    /// this call reads. A UUID that is no such version stays the series it is
    /// taken for, unchecked: the read or command that uses it admits it.
    ///
    /// # Errors
    ///
    /// Returns invalid input for anything but a bare UUID, or an engine read
    /// failure.
    pub(crate) async fn resolve_goal_series(&self, raw: &str) -> Result<GoalHandle, ToolError> {
        let named = self.resolve_goal(raw)?;
        let reader = self.engine().row_reader(self.authz()).await?;
        Ok(series_named(&reader.goal_series(&[named]).await?, named))
    }

    /// [`Self::resolve_goal_series`] of each of `raw`, in the same order.
    pub(crate) async fn resolve_each_goal_series(
        &self,
        raw: impl IntoIterator<Item = &String>,
    ) -> Result<Vec<GoalHandle>, ToolError> {
        let named = raw
            .into_iter()
            .map(|goal| self.resolve_goal(goal))
            .collect::<Result<Vec<_>, _>>()?;
        if named.is_empty() {
            return Ok(Vec::new());
        }
        let reader = self.engine().row_reader(self.authz()).await?;
        let read = reader.goal_series(&named).await?;
        Ok(named
            .iter()
            .map(|goal| series_named(&read, *goal))
            .collect())
    }

    /// The memory series `raw` names, by its own UUID or by that of any version
    /// this call reads, as [`Self::resolve_goal_series`] does for a Goal.
    ///
    /// # Errors
    ///
    /// Returns invalid input for anything but a bare UUID, or an engine read
    /// failure.
    pub(crate) async fn resolve_memory_series(&self, raw: &str) -> Result<SeriesHandle, ToolError> {
        let named = self.resolve_memory(raw)?;
        let reader = self.engine().row_reader(self.authz()).await?;
        Ok(reader
            .memory_series(named)
            .await?
            .unwrap_or_else(|| SeriesHandle::new(named.into_inner())))
    }

    /// Resolve the layer of a readable stored memory, without trusting the caller.
    ///
    /// # Errors
    ///
    /// Returns invalid input, not found, or an engine read failure.
    pub async fn resolve_memory_with_kind(
        &self,
        raw: &str,
    ) -> Result<(MemoryId, MemoryKind), ToolError> {
        let memory_id = self.resolve_memory(raw)?;
        self.resolve_memory_id_with_kind(memory_id).await
    }

    pub(crate) async fn resolve_memory_id_with_kind(
        &self,
        memory_id: MemoryId,
    ) -> Result<(MemoryId, MemoryKind), ToolError> {
        self.resolve_memory_ids_with_kind(&[memory_id])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ToolError::memory_not_found(memory_id.into_inner()))
    }

    /// [`Self::resolve_memory_id_with_kind`] for each of `ids`, in order, with
    /// one authorization lookup for all of them; the first unreadable id is
    /// the error.
    pub(crate) async fn resolve_memory_ids_with_kind(
        &self,
        ids: &[MemoryId],
    ) -> Result<Vec<(MemoryId, MemoryKind)>, ToolError> {
        self.engine()
            .memory_kinds(self.authz(), ids)
            .await?
            .into_iter()
            .map(|(id, kind)| {
                MemoryKind::of(kind)
                    .map(|class| (id, class))
                    .ok_or_else(|| ToolError::InvalidInput("expected a memory".into()))
            })
            .collect()
    }
}
