//! One test per refusal the stream itself earns, each fed its bad stream.
//! The refusals only a store can give are tested against Postgres.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{OwnerExportStream, OwnerImport, OwnerImportRefusal, StagedOwnerImport};
use crate::owner_inverse::{FilePlacements, NOT_CARRIED_COLUMN, NotCarriedReason};
use crate::owner_inverse::{
    OwnerExportHeader, OwnerExportPin, OwnerExportPinKind, OwnerExportRecord, OwnerExportTarget,
    OwnerExportTrailer, OwnerSurfaces,
};
use crate::{FileLocator, GroupId, ObjectStoreId, OwnerId, UserId};

const STORE: u16 = 1;
const MEMORY: &str = "proxiima_core.memory";
const NOTE: &str = "proxiima_core.agent_note_v1";
const NOTE_SCHEMA: &str = "core/agent-note-v1";
const SKETCH: &str = "proxiima_core.sketch";
const BLOB: &str = "proxiima_core.blob";
const UPLOADS: &str = "proxiima_core.blob_uploads";

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&crate::SpiiceRegistry::new().freeze_or_panic_for_tests())
}

/// One owner's stream, built record by record the way the export writes it.
struct Fixture {
    user: UserId,
    store: u16,
    surfaces: Vec<(&'static str, Vec<Value>)>,
    pins: Vec<OwnerExportPin>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            user: UserId::new(Uuid::now_v7()),
            store: STORE,
            surfaces: Vec::new(),
            pins: Vec::new(),
        }
    }

    fn owner(&self) -> OwnerId {
        OwnerId::from(self.user)
    }

    /// A note Fact version: its memory row and its sidecar row.
    fn note(mut self) -> (Self, Uuid) {
        let t = crate::new_memory_uuid(STORE);
        let memory = json!({
            "t": t, "handle": Uuid::now_v7(), "kind": "fact",
            "owner_id": self.owner().into_inner(), "schema_id": NOTE_SCHEMA,
        });
        self.push(MEMORY, memory);
        self.push(NOTE, json!({"t": t, "title": "a note"}));
        (self, t)
    }

    fn push(&mut self, table: &'static str, row: Value) {
        match self.surfaces.iter_mut().find(|(name, _)| *name == table) {
            Some((_, rows)) => rows.push(row),
            None => self.surfaces.push((table, vec![row])),
        }
    }

    fn pin(mut self, source_t: Uuid, target_t: Uuid) -> Self {
        self.pins.push(OwnerExportPin {
            source_t,
            target_t,
            kind: OwnerExportPinKind::Origin,
        });
        self
    }

    fn header(&self) -> OwnerExportRecord {
        OwnerExportRecord::Header(OwnerExportHeader {
            operation_id: Uuid::now_v7(),
            target: OwnerExportTarget::PersonalOwner { user_id: self.user },
            owner: self.owner(),
            store_number: self.store,
            derived_requester: None,
            derived_auth_path: "HostBearer".into(),
            exported_at: time::OffsetDateTime::UNIX_EPOCH,
        })
    }

    fn records(&self) -> Vec<OwnerExportRecord> {
        let mut records = vec![self.header()];
        let mut counts = BTreeMap::new();
        for (table, rows) in &self.surfaces {
            counts.insert((*table).to_owned(), rows.len());
            if rows.is_empty() {
                records.push(OwnerExportRecord::EmptySurface {
                    table: (*table).to_owned(),
                });
            }
            records.extend(rows.iter().map(|row| OwnerExportRecord::Row {
                table: (*table).to_owned(),
                row: row.clone(),
            }));
        }
        records.extend(self.pins.iter().cloned().map(OwnerExportRecord::Pin));
        counts.insert(super::EDGES_COUNT_KEY.to_owned(), self.pins.len());
        records.push(OwnerExportRecord::Trailer(OwnerExportTrailer { counts }));
        records
    }

    fn bytes(&self) -> Vec<u8> {
        lines(&self.records())
    }

    fn stage(&self) -> Result<OwnerImport, OwnerImportRefusal> {
        stage(&self.bytes())
    }

    /// A blob and one upload receipt of it, in `status`.
    fn upload(mut self, status: &str, mounted_from: Option<Uuid>) -> (Self, Uuid, Uuid) {
        let blob_id = Uuid::now_v7();
        let upload_id = Uuid::now_v7();
        self.push(
            BLOB,
            json!({"blob_id": blob_id, "schema_id": "core/uploaded-blob-v1", "content_hash": hex(1)}),
        );
        self.push(UPLOADS, receipt(upload_id, blob_id, status, mounted_from));
        (self, blob_id, upload_id)
    }

    fn staged(&self) -> Result<StagedOwnerImport, OwnerImportRefusal> {
        OwnerImport::stage(OwnerExportStream::parse(&self.bytes())?, &surfaces(), STORE)
    }
}

fn lines(records: &[OwnerExportRecord]) -> Vec<u8> {
    records
        .iter()
        .flat_map(|record| record.to_jsonl_line().expect("a record encodes"))
        .collect()
}

fn stage(bytes: &[u8]) -> Result<OwnerImport, OwnerImportRefusal> {
    OwnerImport::stage(OwnerExportStream::parse(bytes)?, &surfaces(), STORE)?
        .place(&FilePlacements::default())
}

/// A 32-byte digest as the export writes a `bytea`.
fn hex(byte: u8) -> String {
    format!("\\x{}", format!("{byte:02x}").repeat(32))
}

/// An upload receipt as the export writes it.
fn receipt(upload_id: Uuid, blob_id: Uuid, status: &str, mounted_from: Option<Uuid>) -> Value {
    let completed = status == "completed";
    json!({
        "upload_id": upload_id, "blob_id": completed.then_some(blob_id),
        "filename": "oven.pdf", "mime": "application/pdf", "expected_byte_len": 7,
        "status": status, "sha256": completed.then(|| hex(2)),
        "content_hash": completed.then(|| hex(1)), "expires_at": "2026-12-09T00:00:00Z",
        "completed_at": completed.then_some("2026-12-09T00:00:00Z"), "aborted_at": null,
        "mounted_from_upload_id": mounted_from,
    })
}

fn locator(key: &str) -> FileLocator {
    FileLocator::new(ObjectStoreId::memory(), "bucket".to_owned(), key.to_owned())
}

#[test]
fn a_stream_stages_with_its_pins_and_endpoints() {
    let (fixture, source) = Fixture::new().note();
    let outside = crate::new_memory_uuid(STORE);
    let (fixture, target) = fixture.note();
    let fixture = fixture.pin(source, target).pin(source, outside);
    let import = fixture.stage().expect("the stream stages");
    assert_eq!(import.owner(), fixture.owner());
    assert_eq!(import.versions().len(), 2);
    assert_eq!(
        import.endpoints().iter().copied().collect::<Vec<_>>(),
        [outside]
    );
    assert_eq!(import.taken().len(), 2);
}

/// The exported person's UUID stands in every place a row can hold one. Only
/// where it says whose the row is or who wrote it does it become the new one.
#[test]
fn a_stream_for_another_person_names_that_person_as_owner_and_writer_alone() {
    const GOAL: &str = "proxiima_core.goal";
    const ORIGINAL: &str = "proxiima_core.decision_sentence_original";
    let mut fixture = Fixture::new();
    let person = Uuid::now_v7();
    let exported = fixture.user.into_inner();
    let colleague = Uuid::now_v7();
    let [mine, theirs, goal] = [(); 3].map(|()| crate::new_memory_uuid(STORE));
    let shouted = exported.to_string().to_uppercase();
    let memory = |t: Uuid, owner: Uuid, by: Value| {
        json!({"t": t, "handle": exported, "kind": "fact", "owner_id": owner,
               "schema_id": NOTE_SCHEMA, "source_id": exported, "by": by, "via": exported})
    };
    let goal = |owner: Uuid, by: Uuid| {
        json!({"t": goal, "handle": colleague, "owner_id": owner, "schema_id": "core/task-v1",
               "title": exported, "text": exported, "by": by, "via": exported})
    };
    let original = |owner: Uuid, by: Uuid| {
        json!({"t": mine, "slot": 0, "owner_id": owner, "noted_in": mine, "words": exported,
               "noted_by": by, "noted_via": exported, "conversation_id": exported})
    };
    let note = json!({"t": mine, "title": exported, "by": exported});
    let mut own = memory(mine, exported, json!(shouted));
    own["owner_id"] = json!(shouted);
    fixture.push(MEMORY, own);
    fixture.push(MEMORY, memory(theirs, exported, json!(colleague)));
    fixture.push(NOTE, note.clone());
    fixture.push(GOAL, goal(exported, exported));
    fixture.push(ORIGINAL, original(exported, exported));

    let import = OwnerExportStream::parse(&fixture.bytes())
        .and_then(|stream| stream.for_person(UserId::new(person)))
        .and_then(|stream| OwnerImport::stage(stream, &surfaces(), STORE))
        .and_then(|staged| staged.place(&FilePlacements::default()))
        .expect("the stream stages for another person");
    assert_eq!(import.owner(), OwnerId::from(UserId::new(person)));
    assert_eq!(import.target().owner(), import.owner());
    let taken: BTreeMap<&str, Vec<Value>> = import
        .taken()
        .iter()
        .map(|staged| {
            let rows = staged.rows().iter().cloned().map(Value::Object);
            (staged.surface().table, rows.collect())
        })
        .collect();
    assert_eq!(
        taken,
        BTreeMap::from([
            (
                MEMORY,
                vec![
                    memory(mine, person, json!(person)),
                    memory(theirs, person, json!(colleague)),
                ]
            ),
            (NOTE, vec![note]),
            (GOAL, vec![goal(person, person)]),
            (ORIGINAL, vec![original(person, person)]),
        ])
    );
}

/// A spiice's table is handed over as a core one is, and its other columns
/// stay whatever they are called.
#[test]
fn a_spiices_row_keeps_every_column_but_its_owner() {
    let core = surfaces();
    let surface = crate::Surface {
        table: "garden.visit_v1",
        ..core.surface(MEMORY).expect("core declares its memories")
    };
    let [exported, person] = [(); 2].map(|()| Uuid::now_v7());
    let visit = |owner: Uuid| {
        let row = json!({"owner_id": owner, "by": exported, "noted_by": exported});
        serde_json::from_value(row).expect("a row is an object")
    };
    let mut staged = [super::StagedSurface {
        surface,
        rows: vec![visit(exported)],
    }];
    super::hand_over(&mut staged, OwnerId::new(exported), UserId::new(person));
    assert_eq!(staged[0].rows, [visit(person)]);
}

#[test]
fn a_groups_stream_goes_to_no_person() {
    let group = GroupId::new(Uuid::now_v7());
    let mut records = Fixture::new().records();
    let OwnerExportRecord::Header(header) = &mut records[0] else {
        panic!("a stream starts with its header");
    };
    header.owner = OwnerId::from(group);
    header.target = OwnerExportTarget::GroupOwner { group_id: group };
    assert_eq!(
        OwnerExportStream::parse(&lines(&records))
            .and_then(|stream| stream.for_person(UserId::new(Uuid::now_v7()))),
        Err(OwnerImportRefusal::GroupForPerson {
            owner: OwnerId::from(group)
        })
    );
}

#[test]
fn an_empty_export_stages() {
    let mut fixture = Fixture::new();
    fixture.surfaces.push((MEMORY, Vec::new()));
    let import = fixture.stage().expect("an empty export stages");
    assert!(import.taken().is_empty());
    assert!(import.versions().is_empty());
}

#[test]
fn a_record_outside_the_closed_set_is_refused() {
    let mut bytes = lines(&[Fixture::new().header()]);
    bytes.extend_from_slice(b"{\"record\":\"edge\",\"table\":\"x\"}\n");
    assert!(matches!(
        stage(&bytes),
        Err(OwnerImportRefusal::NotARecord { line: 1, .. })
    ));
}

#[test]
fn a_pin_kind_outside_the_closed_set_is_refused() {
    let mut bytes = lines(&[Fixture::new().header()]);
    bytes.extend_from_slice(
        format!(
            "{{\"kind\":\"edge\",\"record\":\"pin\",\"source_t\":\"{}\",\"target_t\":\"{}\"}}\n",
            Uuid::nil(),
            Uuid::nil()
        )
        .as_bytes(),
    );
    assert!(matches!(
        stage(&bytes),
        Err(OwnerImportRefusal::NotARecord { line: 1, .. })
    ));
}

#[test]
fn a_stream_cut_mid_line_is_refused() {
    let mut bytes = Fixture::new().note().0.bytes();
    bytes.pop();
    assert_eq!(
        stage(&bytes).unwrap_err(),
        OwnerImportRefusal::UnterminatedLine
    );
}

#[test]
fn a_stream_without_its_header_is_refused() {
    let records = Fixture::new().records();
    assert_eq!(
        stage(&lines(&records[1..])).unwrap_err(),
        OwnerImportRefusal::NoHeader
    );
}

#[test]
fn a_stream_without_its_trailer_is_refused() {
    let records = Fixture::new().note().0.records();
    assert_eq!(
        stage(&lines(&records[..records.len() - 1])).unwrap_err(),
        OwnerImportRefusal::NoTrailer
    );
}

#[test]
fn a_record_after_the_trailer_or_a_row_after_the_pins_is_refused() {
    let (fixture, t) = Fixture::new().note();
    let mut records = fixture.records();
    records.push(records[1].clone());
    assert!(matches!(
        stage(&lines(&records)),
        Err(OwnerImportRefusal::OutOfPlace { .. })
    ));

    let fixture = fixture.pin(t, t);
    let mut records = fixture.records();
    let trailer = records.pop().expect("a trailer");
    records.push(records[1].clone());
    records.push(trailer);
    assert!(matches!(
        stage(&lines(&records)),
        Err(OwnerImportRefusal::OutOfPlace { .. })
    ));
}

#[test]
fn a_surface_streamed_in_two_places_is_refused() {
    let (fixture, _) = Fixture::new().note();
    let (fixture, _) = fixture.note();
    let mut records = fixture.records();
    // memory, memory, note, note -> memory, note, memory, note
    records.swap(2, 3);
    assert_eq!(
        stage(&lines(&records)).unwrap_err(),
        OwnerImportRefusal::SplitSurface {
            table: MEMORY.to_owned()
        }
    );
}

#[test]
fn a_trailer_whose_counts_disagree_is_refused() {
    let (fixture, _) = Fixture::new().note();
    let mut records = fixture.records();
    let Some(OwnerExportRecord::Trailer(trailer)) = records.last_mut() else {
        panic!("the last record is the trailer");
    };
    trailer.counts.insert(MEMORY.to_owned(), 2);
    assert!(matches!(
        stage(&lines(&records)),
        Err(OwnerImportRefusal::CountMismatch { .. })
    ));
}

#[test]
fn a_header_whose_target_names_another_owner_is_refused() {
    let fixture = Fixture::new();
    let mut records = fixture.records();
    let OwnerExportRecord::Header(header) = &mut records[0] else {
        panic!("the first record is the header");
    };
    header.target = OwnerExportTarget::PersonalOwner {
        user_id: UserId::new(Uuid::now_v7()),
    };
    assert_eq!(
        stage(&lines(&records)).unwrap_err(),
        OwnerImportRefusal::HeaderOwnerMismatch {
            owner: fixture.owner()
        }
    );
}

#[test]
fn rows_of_a_surface_this_store_does_not_carry_are_refused() {
    let mut fixture = Fixture::new();
    fixture.push("elsewhere.thing_v1", json!({"t": Uuid::now_v7()}));
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::UndeclaredSurface {
            table: "elsewhere.thing_v1".to_owned()
        }
    );
    // An empty surface of another store's has nothing to take.
    let mut fixture = Fixture::new();
    fixture.surfaces.push(("elsewhere.thing_v1", Vec::new()));
    fixture
        .stage()
        .expect("an empty unknown surface is nothing to take");
}

#[test]
fn a_completed_upload_is_written_where_its_object_was_placed() {
    let (fixture, blob_id, upload_id) = Fixture::new().upload("completed", None);
    let (fixture, _, _) = fixture.upload("aborted", None);
    let (fixture, _, _) = fixture.upload("pending", None);
    let staged = fixture.staged().expect("the stream stages");
    let [file] = staged.files() else {
        panic!("one object: {:?}", staged.files());
    };
    assert_eq!(
        (file.blob_id(), file.minting_upload_id()),
        (blob_id, upload_id)
    );
    assert_eq!(file.digests().byte_len, 7);
    assert_eq!(file.digests().sha256, [2; 32]);
    assert_eq!(file.digests().content_hash, [1; 32]);

    let mut placements = FilePlacements::default();
    placements.place(file, locator("objects/one"));
    let import = staged.place(&placements).expect("every object is placed");
    let written = import
        .taken()
        .iter()
        .find(|surface| surface.surface().table == UPLOADS)
        .expect("the completed receipt is written");
    let [row] = written.rows() else {
        panic!("only the completed receipt: {:?}", written.rows());
    };
    assert_eq!(row["object_key"], "objects/one");
    assert_eq!(row["bucket"], "bucket");
    assert_eq!(row["object_store"], ObjectStoreId::memory().as_str());
    // The receipts of uploads that never completed carry no bytes: storage
    // reads them through the row contract and writes none.
    let left = import
        .left()
        .iter()
        .find(|surface| surface.surface().table == UPLOADS)
        .expect("the other receipts are left out");
    assert_eq!(left.rows().len(), 2);
}

#[test]
fn a_file_declared_not_carried_is_written_with_its_reason() {
    let (fixture, _, _) = Fixture::new().upload("completed", None);
    let staged = fixture.staged().expect("the stream stages");
    let [file] = staged.files() else {
        panic!("one object: {:?}", staged.files());
    };
    let mut placements = FilePlacements::default();
    let reason = NotCarriedReason::parse("not_held").expect("a reason");
    placements.declare_not_carried(file, locator("objects/absent"), reason);
    let import = staged
        .place(&placements)
        .expect("declared counts as placed");
    let written = import
        .taken()
        .iter()
        .find(|surface| surface.surface().table == UPLOADS)
        .expect("the receipt is written");
    assert_eq!(written.rows()[0]["object_key"], "objects/absent");
    assert_eq!(written.rows()[0][NOT_CARRIED_COLUMN], "not_held");
}

#[test]
fn a_reason_is_one_short_lowercase_word() {
    for good in ["not_held", "over_its_bound", "a1"] {
        assert_eq!(NotCarriedReason::parse(good).expect(good).as_str(), good);
    }
    for bad in ["", "Not_held", "not held", "_x", "1x", &"x".repeat(65)] {
        assert!(NotCarriedReason::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_fact_citing_an_upload_that_never_completed_is_refused() {
    let (fixture, blob_id, _) = Fixture::new().upload("aborted", None);
    let (mut fixture, _) = fixture.note();
    let (_, memories) = fixture
        .surfaces
        .iter_mut()
        .find(|(table, _)| *table == MEMORY)
        .expect("the memory");
    memories[0]["blob_id"] = json!(blob_id);
    assert_eq!(
        fixture.staged().unwrap_err(),
        OwnerImportRefusal::BrokenRule {
            table: UPLOADS.to_owned(),
            rule: "a cited uploaded file has a completed upload".to_owned(),
        }
    );
}

#[test]
fn a_file_no_store_placed_is_refused_by_its_blob() {
    let (fixture, blob_id, _) = Fixture::new().upload("completed", None);
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::UnplacedFile { blob_id }
    );
}

#[test]
fn two_receipts_of_one_object_name_one_file() {
    let (mut fixture, blob_id, upload_id) = Fixture::new().upload("completed", None);
    fixture.push(
        UPLOADS,
        receipt(Uuid::now_v7(), blob_id, "completed", Some(upload_id)),
    );
    let staged = fixture.staged().expect("the stream stages");
    let [file] = staged.files() else {
        panic!("one object: {:?}", staged.files());
    };
    let mut placements = FilePlacements::default();
    placements.place(file, locator("objects/shared"));
    let import = staged
        .place(&placements)
        .expect("one placement serves both");
    let written = import
        .taken()
        .iter()
        .find(|surface| surface.surface().table == UPLOADS)
        .expect("written");
    assert_eq!(written.rows().len(), 2);
    assert!(
        written
            .rows()
            .iter()
            .all(|row| row["object_key"] == "objects/shared")
    );
}

#[test]
fn a_receipt_whose_content_its_blob_does_not_hold_is_refused() {
    let (mut fixture, _, _) = Fixture::new().upload("completed", None);
    let (_, rows) = fixture
        .surfaces
        .iter_mut()
        .find(|(table, _)| *table == UPLOADS)
        .expect("receipts");
    rows[0]["content_hash"] = json!(hex(9));
    assert!(matches!(
        fixture.staged(),
        Err(OwnerImportRefusal::BrokenRule { table, .. }) if table == UPLOADS
    ));
}

#[test]
fn a_completed_receipt_without_its_digest_is_refused() {
    let (mut fixture, _, _) = Fixture::new().upload("completed", None);
    let (_, rows) = fixture
        .surfaces
        .iter_mut()
        .find(|(table, _)| *table == UPLOADS)
        .expect("receipts");
    rows[0]["sha256"] = Value::Null;
    assert_eq!(
        fixture.staged().unwrap_err(),
        OwnerImportRefusal::BadValue {
            table: UPLOADS.to_owned(),
            column: "sha256".to_owned(),
        }
    );
}

#[test]
fn a_memory_of_an_unregistered_schema_is_refused_by_name() {
    let mut fixture = Fixture::new();
    let owner = fixture.owner().into_inner();
    fixture.push(
        MEMORY,
        json!({"t": crate::new_memory_uuid(STORE), "handle": Uuid::now_v7(),
               "owner_id": owner, "schema_id": "elsewhere/task-ended-v1", "kind": "fact"}),
    );
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::UnregisteredSchema {
            schema: "elsewhere/task-ended-v1".to_owned()
        }
    );
}

#[test]
fn a_row_of_another_owner_is_refused() {
    let mut fixture = Fixture::new();
    fixture.push(
        MEMORY,
        json!({"t": crate::new_memory_uuid(STORE), "handle": Uuid::now_v7(),
               "owner_id": Uuid::now_v7(), "schema_id": NOTE_SCHEMA, "kind": "fact"}),
    );
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::ForeignRow {
            table: MEMORY.to_owned()
        }
    );
}

#[test]
fn a_sidecar_row_reaching_no_memory_of_the_stream_is_refused() {
    let (mut fixture, _) = Fixture::new().note();
    fixture.push(NOTE, json!({"t": crate::new_memory_uuid(STORE)}));
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::ForeignRow {
            table: NOTE.to_owned()
        }
    );
}

#[test]
fn an_owned_row_keyed_by_a_version_outside_the_stream_is_refused() {
    let (mut fixture, _) = Fixture::new().note();
    let owner = fixture.owner().into_inner();
    fixture.push(
        SKETCH,
        json!({"t": crate::new_memory_uuid(STORE), "owner_id": owner,
               "kind": "memory", "text": "a sketch"}),
    );
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::ForeignRow {
            table: SKETCH.to_owned()
        }
    );
}

#[test]
fn a_column_the_export_does_not_carry_is_refused() {
    let (mut fixture, t) = Fixture::new().note();
    let owner = fixture.owner().into_inner();
    fixture.push(
        SKETCH,
        json!({"t": t, "owner_id": owner, "kind": "memory", "text": "a sketch",
               "embed_text": "not exported"}),
    );
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::UndeclaredColumn {
            table: SKETCH.to_owned(),
            column: "embed_text".to_owned(),
        }
    );
}

#[test]
fn a_stream_of_another_store_number_is_refused() {
    let mut fixture = Fixture::new();
    fixture.store = STORE + 1;
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::StoreNumber {
            stream: STORE + 1,
            store: STORE
        }
    );
}

#[test]
fn a_version_minted_under_another_store_number_is_refused() {
    let mut fixture = Fixture::new();
    let owner = fixture.owner().into_inner();
    let t = crate::new_memory_uuid(STORE + 1);
    fixture.push(
        MEMORY,
        json!({"t": t, "handle": Uuid::now_v7(), "owner_id": owner,
               "schema_id": NOTE_SCHEMA, "kind": "fact"}),
    );
    assert_eq!(
        fixture.stage().unwrap_err(),
        OwnerImportRefusal::ForeignId { id: t }
    );
}

#[test]
fn import_id_times_at_the_bound_and_one_millisecond_past_it_match_ledger_vectors() {
    #[derive(serde::Deserialize)]
    struct Vector {
        #[serde(rename = "in")]
        input: (String, bool),
        out: bool,
    }

    let vectors: Value = serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
        .expect("ledger vectors are valid JSON");
    let cases: Vec<Vector> =
        serde_json::from_value(vectors["Proxiima.Identity.importIdTimeAllowed"].clone())
            .expect("the ledger emits the import clock decision");
    assert_eq!(cases.len(), 8);
    for case in cases {
        let (kind, past_bound) = case.input;
        let (mut fixture, source) = Fixture::new().note();
        let id = crate::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::DAY)
            .new_uuid(STORE);
        let owner = fixture.owner();
        match kind.as_str() {
            "memoryVersion" => fixture.push(MEMORY, json!({"t": id, "owner_id": owner})),
            "goalVersion" => {
                fixture.push("proxiima_core.goal", json!({"t": id, "owner_id": owner}));
            }
            "conversationEraseBound" => fixture.push(
                "proxiima_core.erased_conversation",
                json!({"until_t": id, "owner_id": owner}),
            ),
            "pinEndpoint" => fixture = fixture.pin(source, id),
            other => panic!("unknown imported ID kind {other}"),
        }
        let mut now = crate::MemoryId::new(id).created_at() - crate::OCCURRED_AT_FUTURE_BOUND;
        if past_bound {
            now -= time::Duration::MILLISECOND;
        }
        let import = fixture.stage().expect("the stream stages without a clock");
        assert_eq!(
            import.check_mint_floor(now),
            if case.out {
                Ok(())
            } else {
                Err(OwnerImportRefusal::FutureId { id })
            },
            "{kind}, past bound: {past_bound}"
        );
    }
}

#[test]
fn a_pin_from_outside_the_stream_is_refused() {
    let (fixture, t) = Fixture::new().note();
    let outside = crate::new_memory_uuid(STORE);
    assert_eq!(
        fixture.pin(outside, t).stage().unwrap_err(),
        OwnerImportRefusal::PinOutsideStream { source_t: outside }
    );
}

#[test]
fn a_pin_target_minted_after_its_source_is_admitted_first() {
    // Ids are minted per process: a version can pin one whose id is higher.
    let (fixture, source) = Fixture::new().note();
    let (fixture, target) = fixture.note();
    assert!(source < target);
    let import = fixture
        .pin(source, target)
        .stage()
        .expect("the stream stages");
    assert!(import.replay_rank(target) < import.replay_rank(source));
}

#[test]
fn pins_that_form_a_cycle_are_refused() {
    let (fixture, first) = Fixture::new().note();
    let (fixture, second) = fixture.note();
    assert_eq!(
        fixture
            .pin(first, second)
            .pin(second, first)
            .stage()
            .unwrap_err(),
        OwnerImportRefusal::NoReplayOrder
    );
}
