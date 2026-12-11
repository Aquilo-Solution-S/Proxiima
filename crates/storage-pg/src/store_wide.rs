//! Base tables no spiice contract declares, each with the reason why.
//!
//! The erase partition, the export bundle and the transfer sweep all
//! enumerate DECLARED surfaces, so none of them can ask whether a table was
//! forgotten. The catalog test asks it from the other side: every base table
//! in `proxiima_core` is a declared surface or an entry here, and every entry
//! here names a table that exists and is not declared (#478).
//!
//! Migration bookkeeping (`_sqlx_migrations`) is excluded structurally.

/// `(table, why)`: a store-wide relation that is about no owner, so no
/// owner verb reaches it.
pub const STORE_WIDE_TABLES: &[(&str, &str)] = &[
    (
        "proxiima_core.export_erase_fence",
        "Never holds a row. Owner export and erase lock it to exclude each other (0049, #493); \
         only its table lock is used.",
    ),
    (
        "proxiima_core.maintenance_lease",
        "Which process holds each store-wide maintenance singleton and until when (0049, #493). \
         Coordination state about no owner.",
    ),
    (
        "proxiima_core.vector_index_unsent_intents",
        "Durable unsent disposition for host vector-index publish intents whose cleanup hit row \
         contention on vector_index_debt (0074, #519). Platform coordination state about no owner.",
    ),
    (
        "proxiima_core.search_continuation_plans",
        "Vector search continuation plans (0076): a search's frozen statements and query \
         vectors for its next pages, kept minutes and shared by every replica. A plan is about \
         a search over many Owners, not an Owner's content, and a continuation authorizes \
         every Owner again.",
    ),
    (
        "proxiima_core.holder_series",
        "The live series the holder counters count (0079): an index of memory_head kept by \
         the holder triggers in the transaction that changes a head while some holder has a \
         cap, so an erase, a forget or a transfer reaches it through memory_head and no verb \
         sweeps it.",
    ),
    (
        "proxiima_core.holder_blob",
        "The distinct blobs each space and writer cite, with the bytes charged at the first \
         citation (0079): kept by the holder triggers beside holder_series, so no verb \
         sweeps it.",
    ),
    (
        "proxiima_core.holder_count",
        "Live memories and cited bytes per space and writer (0079): kept by the holder \
         triggers beside holder_series, so no verb sweeps it.",
    ),
    (
        "proxiima_core.holder_space_count",
        "The sum of each space's holder_count rows (0079): kept by the holder triggers \
         beside them, so no verb sweeps it.",
    ),
    (
        "proxiima_core.memory_owner_move_count",
        "The store's count of memory owner moves (0090): one row the deferred trigger \
         memory_head_owner_moves adds to as a head changes owner, and hosts read. A count over every owner, \
         not an owner's content.",
    ),
    (
        "proxiima_core.store_identity",
        "The deployment's immutable numeric routing identity. This singleton is platform \
         configuration shared by every owner, with no owner data to export, transfer or erase.",
    ),
    (
        "proxiima_core.owner_rls_epoch",
        "Platform-owned RLS epoch state used to invalidate owner-scope claims; it is migration \
         and runtime metadata, not owner data or a spiice surface.",
    ),
    (
        "proxiima_core.closed_handle",
        "A dormant tombstone domain: no verb writes it, only tests do. The pin trigger (0035) \
         refuses a new pin to a listed handle, so a row records that a handle may never be \
         pinned again, a fact about the handle space rather than about any owner. Dropping the \
         table is a separate decision.",
    ),
    (
        "proxiima_core.spiice_surface",
        "The registry's own stamp domain: which tables a memory row may stamp. Schema metadata \
         written by migrations, identical for every owner, and the relation the surface \
         declarations are checked AGAINST.",
    ),
    (
        "proxiima_core.owner_follows",
        "Which spiice tables are Follows sidecars: schema metadata the host writes from its \
         registry at migration, identical for every owner, and the relation the installer reads \
         to give those tables the follows owner RLS.",
    ),
    (
        "proxiima_core.owner_rls_table",
        "Which class and owner column the installers applied to each spiice table: schema \
         metadata written by the installers at migration, identical for every owner, and the \
         relation boot reads to reinstall the generated owner policies.",
    ),
    (
        "proxiima_core.owner_rls_installed",
        "The text of the owner policies core created on each spiice table: platform deployment \
         metadata that boot compares with the catalog, not owner data or a spiice surface.",
    ),
    (
        "proxiima_core.schema_evolution",
        "Completed schema-evolution declarations: platform-owned deployment metadata that \
         fences completed source schemas and is not owner data or a spiice surface.",
    ),
    (
        "proxiima_core.schema_evolution_authority",
        "Transaction-scoped schema-evolution permits: platform migration metadata that is \
         drained before commit and is not owner data or a spiice surface.",
    ),
    (
        "proxiima_core.lexical_languages",
        "The FK domain of permitted regconfig values. Schema metadata written by migrations, \
         identical for every owner.",
    ),
    (
        "proxiima_core.lexical_default",
        "The deployment's default lexical configuration: one row, an operator setting, owned \
         by nobody.",
    ),
    (
        "proxiima_core.installation",
        "This deployment's own identity: one row minted at install, write-once, identical for \
         every owner and about none of them. Erasing it would orphan every broker message \
         already stamped with it.",
    ),
    (
        "proxiima_core.publication_backlog",
        "The publisher's estimate of the undelivered outbox backlog (0052, #491): one row, \
         platform-written, about no owner.",
    ),
    (
        "proxiima_core.publication_consumer",
        "The deployment's registry of outbox consumers: operator configuration, \
         platform-written, identical for every owner and about none of them.",
    ),
];
