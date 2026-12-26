-- One Owner's embedding state is read by that Owner's rows. Without an index
-- that starts with the Owner, the read scanned every embedding head and every
-- index debt row in the store.
--
-- Additive: building each index reads its whole table once and changes no row.
-- Each `CREATE INDEX` takes a SHARE lock that lasts until the migration
-- commits: writes to the table wait, reads go on. The lock on `embedding_heads`
-- is so held through the second build as well. For example, on an invented
-- store the build on 2.16 million `embedding_heads` rows took 1.7 s, and the
-- one on 217 thousand `vector_index_debt` rows under 0.2 s.

CREATE INDEX embedding_heads_owner_model_idx
    ON proxiima_core.embedding_heads USING btree (owner_id, model_id, dim);

CREATE INDEX vector_index_debt_owner_model_idx
    ON proxiima_core.vector_index_debt USING btree (owner_id, model_id, dim);
