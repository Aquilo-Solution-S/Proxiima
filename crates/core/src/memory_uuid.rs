//! Memory UUID layout and the process-wide monotonic generator.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

const TIMESTAMP_BITS: usize = crate::ledger!(Proxiima.Identity.uuidTimestampBits);
const COUNTER_BITS: usize = crate::ledger!(Proxiima.Identity.uuidCounterBits);
const MAX_MILLIS: u64 = (1 << TIMESTAMP_BITS) - 1;
const MAX_COUNTER: u16 = (1 << COUNTER_BITS) - 1;
static GENERATOR: Mutex<Generator> = Mutex::new(Generator { previous: None });

#[derive(Debug, Default)]
struct Generator {
    previous: Option<(u64, u16)>,
}

impl Generator {
    fn mint(
        &mut self,
        clock_millis: u64,
        mut random: [u8; 16],
        store_number: u16,
        floor: Option<Uuid>,
    ) -> Option<Uuid> {
        let floor = floor.map(|floor| {
            let bytes = floor.as_bytes();
            (
                timestamp_millis(floor),
                u16::from_be_bytes([bytes[6], bytes[7]]) & MAX_COUNTER,
            )
        });
        let previous = self.previous.max(floor);
        let seed = u16::from_be_bytes([random[6], random[7]]) & MAX_COUNTER;
        // `Proxiima.Identity.monotonicMint`. A timestamp overflow leaves the generator unchanged.
        let (millis, counter) = match previous {
            Some((millis, counter)) if clock_millis <= millis => {
                if counter == MAX_COUNTER {
                    (millis + 1, seed)
                } else {
                    (millis, counter + 1)
                }
            }
            Some(_) | None => (clock_millis, seed),
        };
        if millis > MAX_MILLIS {
            return None;
        }
        self.previous = Some((millis, counter));
        random[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
        random[6..8].copy_from_slice(&(0x8000 | counter).to_be_bytes());
        random[8] = (random[8] & 0x3f) | 0x80;
        random[10..12].copy_from_slice(&store_number.to_be_bytes());
        Some(Uuid::from_bytes(random))
    }
}

/// Process-wide or test-isolated monotonic `UUIDv8` generator.
///
/// Production storage uses [`Self::process_global`], which shares one
/// monotonic state and reads the system clock. Under `testkit`, tests can build
/// an isolated generator with a shifted clock (`with_clock_offset_for_tests`)
/// to simulate a second process whose clock runs behind or ahead without
/// affecting any other test.
#[derive(Debug)]
pub struct MemoryUuidGenerator {
    #[cfg(any(test, feature = "testkit"))]
    isolated: Option<(Mutex<Generator>, i64)>,
}

impl Default for MemoryUuidGenerator {
    fn default() -> Self {
        Self::process_global()
    }
}

impl MemoryUuidGenerator {
    /// Use the process-wide monotonic generator and the system clock.
    #[must_use]
    pub const fn process_global() -> Self {
        Self {
            #[cfg(any(test, feature = "testkit"))]
            isolated: None,
        }
    }

    /// Test-only generator with its own monotonic state and a clock shifted
    /// by `offset` relative to the system clock, simulating another process.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_clock_offset_for_tests(offset: time::Duration) -> Self {
        let offset_ms = i64::try_from(offset.whole_milliseconds())
            .expect("clock offset fits in signed milliseconds");
        Self {
            isolated: Some((Mutex::new(Generator { previous: None }), offset_ms)),
        }
    }

    /// Mint a time-ordered `UUIDv8` carrying `store_number`.
    ///
    /// # Panics
    ///
    /// Panics if the clock precedes the Unix epoch or exceeds 48 bits.
    #[must_use]
    pub fn new_uuid(&self, store_number: u16) -> Uuid {
        mint_with(self, store_number, None).expect("memory UUID timestamp exceeds 48 bits")
    }

    /// Mint a memory UUID strictly after `floor`.
    ///
    /// Returns `None` if advancing `floor` or the clock exceeds 48 bits.
    ///
    /// # Panics
    ///
    /// Panics if the clock precedes the Unix epoch.
    #[must_use]
    pub fn new_uuid_after(&self, store_number: u16, floor: Uuid) -> Option<Uuid> {
        mint_with(self, store_number, Some(floor))
    }
}

#[cfg(any(test, feature = "testkit"))]
fn mint_with(
    generator: &MemoryUuidGenerator,
    store_number: u16,
    floor: Option<Uuid>,
) -> Option<Uuid> {
    if let Some((isolated, offset_ms)) = &generator.isolated {
        let mut isolated = isolated
            .lock()
            .expect("isolated memory UUID generator mutex poisoned");
        let now_ms = i128::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("memory UUID clock precedes Unix epoch")
                .as_millis(),
        )
        .expect("system clock fits in i128");
        let shifted = now_ms + i128::from(*offset_ms);
        let millis = u64::try_from(shifted.max(0)).expect("memory UUID timestamp exceeds 48 bits");
        return isolated.mint(millis, *Uuid::new_v4().as_bytes(), store_number, floor);
    }
    mint_memory_uuid(store_number, floor)
}

#[cfg(not(any(test, feature = "testkit")))]
fn mint_with(
    _generator: &MemoryUuidGenerator,
    store_number: u16,
    floor: Option<Uuid>,
) -> Option<Uuid> {
    mint_memory_uuid(store_number, floor)
}

/// Mint a time-ordered `UUIDv8` carrying the configured store number.
///
/// All calls in this process share one timestamp and counter. Frozen or
/// regressing clocks keep that order. Counter exhaustion advances logical
/// time by one millisecond without waiting for the clock.
///
/// # Panics
///
/// Panics if the system clock precedes the Unix epoch, or if the timestamp
/// exceeds the layout's 48-bit millisecond range.
#[must_use]
pub fn new_memory_uuid(store_number: u16) -> Uuid {
    mint_memory_uuid(store_number, None).expect("memory UUID timestamp exceeds 48 bits")
}

/// Mint a memory UUID strictly after an existing revision's UUID.
///
/// The revision's timestamp and counter set the floor for the process-wide
/// generator used by [`new_memory_uuid`]. The new UUID exceeds that floor
/// regardless of its store number and random bits, even for a revision from
/// a process whose clock is ahead. Later ordinary mints retain that floor.
///
/// Returns `None` if advancing the floor or the clock would exceed the layout's
/// 48-bit timestamp range. A refused mint leaves the generator state unchanged.
///
/// # Panics
///
/// Panics if the system clock precedes the Unix epoch.
#[must_use]
pub fn new_memory_uuid_after(store_number: u16, floor: Uuid) -> Option<Uuid> {
    mint_memory_uuid(store_number, Some(floor))
}

fn mint_memory_uuid(store_number: u16, floor: Option<Uuid>) -> Option<Uuid> {
    let mut generator = GENERATOR
        .lock()
        .expect("memory UUID generator mutex poisoned");
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("memory UUID clock precedes Unix epoch")
        .as_millis();
    generator.mint(
        u64::try_from(millis).expect("memory UUID timestamp exceeds 48 bits"),
        *Uuid::new_v4().as_bytes(),
        store_number,
        floor,
    )
}

/// Read the issuing store's number from a memory UUID.
#[must_use]
pub const fn memory_store_number(id: Uuid) -> u16 {
    let bytes = id.as_bytes();
    u16::from_be_bytes([bytes[10], bytes[11]])
}

pub(crate) fn created_at(id: Uuid) -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp_millis(id)) * 1_000_000)
        .expect("48-bit millisecond timestamp is representable")
}

fn timestamp_millis(id: Uuid) -> u64 {
    let bytes = id.as_bytes();
    u64::from_be_bytes([
        0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn randomness(counter: u16) -> [u8; 16] {
        let mut bytes = [0xff; 16];
        bytes[6..8].copy_from_slice(&counter.to_be_bytes());
        bytes
    }

    #[test]
    fn monotonic_mint_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            inputs: [String; 3],
            out: serde_json::Value,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.Identity.monotonicMint"].clone())
                .expect("the ledger emits mint decisions");
        let mut replayed = 0;
        for Vector { inputs, out } in rows {
            let [clock, counter, range] = inputs.each_ref().map(String::as_str);
            let previous_counter = match counter {
                "available" => 9,
                "exhausted" => MAX_COUNTER,
                _ => panic!("unknown counter space {counter}"),
            };
            let (clock_millis, previous_millis) = match (clock, counter, range) {
                ("aheadOrUnbound", _, "fits") => (101, 100),
                ("aheadOrUnbound", _, "overflow") => (MAX_MILLIS + 1, MAX_MILLIS),
                ("atOrBehind", _, "fits") => (100, 100),
                ("atOrBehind", "exhausted", "overflow") => (MAX_MILLIS, MAX_MILLIS),
                // An increment within the same millisecond cannot overflow a valid timestamp.
                ("atOrBehind", "available", "overflow") => continue,
                _ => panic!("unknown mint inputs {inputs:?}"),
            };
            let mut generator = Generator::default();
            let floor = generator
                .mint(previous_millis, randomness(previous_counter), 3, None)
                .expect("mint a valid floor");
            let before = generator.previous;
            let seed = 7;
            let minted = generator.mint(clock_millis, randomness(seed), 3, Some(floor));
            // `Proxiima.Identity.monotonicMint`.
            let expected = match (
                out.get("ok").and_then(serde_json::Value::as_str),
                out.get("error").and_then(serde_json::Value::as_str),
            ) {
                (Some("reseedAtClock"), None) => Some((clock_millis, seed)),
                (Some("incrementCounter"), None) => Some((previous_millis, previous_counter + 1)),
                (Some("reseedNextMillisecond"), None) => Some((previous_millis + 1, seed)),
                (None, Some("timestampOverflow")) => None,
                _ => panic!("unknown mint outcome {out}"),
            };
            let observed = minted.map(|id| {
                let bytes = id.as_bytes();
                (
                    timestamp_millis(id),
                    u16::from_be_bytes([bytes[6], bytes[7]]) & MAX_COUNTER,
                )
            });
            assert_eq!(observed, expected, "{inputs:?}");
            assert_eq!(generator.previous, expected.or(before), "{inputs:?}");
            replayed += 1;
        }
        assert_eq!(replayed, 7);
    }

    #[test]
    fn layout_carries_timestamp_version_variant_store_and_randomness() {
        let mut generator = Generator::default();
        let millis = 0x0192_f3a4_7b1c;
        let id = generator
            .mint(millis, randomness(0xa2e), 3, None)
            .expect("mint fixture");
        assert_eq!(id.to_string(), "0192f3a4-7b1c-8a2e-bfff-0003ffffffff");
        assert_eq!(memory_store_number(id), 3);
        assert_eq!(id.get_version_num(), 8);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
        assert_eq!(
            created_at(id).unix_timestamp_nanos(),
            i128::from(millis) * 1_000_000
        );
        assert_eq!(crate::MemoryId::new(id).created_at(), created_at(id));
        for store in [0, 1, u16::MAX] {
            assert_eq!(
                memory_store_number(
                    generator
                        .mint(millis, [0; 16], store, None)
                        .expect("mint fixture")
                ),
                store
            );
        }
    }

    #[test]
    fn frozen_and_regressing_clocks_increment_until_logical_time_advances() {
        let mut generator = Generator::default();
        let first = generator
            .mint(100, randomness(MAX_COUNTER - 1), 3, None)
            .expect("mint fixture");
        let frozen = generator
            .mint(100, randomness(9), 5, None)
            .expect("mint fixture");
        let overflow = generator
            .mint(99, randomness(7), 3, None)
            .expect("mint fixture");
        let regressed = generator
            .mint(99, randomness(0), 3, None)
            .expect("mint fixture");
        let recovered = generator
            .mint(102, randomness(2), 3, None)
            .expect("mint fixture");
        let ids = [first, frozen, overflow, regressed, recovered];
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(frozen.as_bytes()[6..8], [0x8f, 0xff]);
        assert_eq!(overflow.as_bytes()[6..8], [0x80, 7]);
        assert_eq!(regressed.as_bytes()[6..8], [0x80, 8]);
        assert_eq!(recovered.as_bytes()[6..8], [0x80, 2]);
        assert_eq!(created_at(overflow).unix_timestamp_nanos(), 101_000_000);
    }

    #[test]
    fn an_observed_revision_floors_the_generator_across_clocks_and_stores() {
        for counter in [0, MAX_COUNTER - 1, MAX_COUNTER] {
            let floor = Generator::default()
                .mint(200, randomness(counter), u16::MAX, None)
                .expect("mint fixture");
            let mut generator = Generator::default();
            let earlier = generator.mint(100, [0; 16], 1, None).expect("mint fixture");
            let revision = generator
                .mint(99, [0; 16], 0, Some(floor))
                .expect("mint fixture");
            let following = generator.mint(98, [0; 16], 1, None).expect("mint fixture");
            assert!(earlier < floor);
            assert!(floor < revision);
            assert!(revision < following);
            assert_eq!(revision.get_version_num(), 8);
            assert_eq!(revision.get_variant(), uuid::Variant::RFC4122);
            assert_eq!(memory_store_number(revision), 0);
            assert_eq!(
                timestamp_millis(revision),
                200 + u64::from(counter == MAX_COUNTER)
            );
        }
    }

    #[test]
    fn an_older_revision_floor_does_not_rewind_process_state() {
        let floor = Generator::default()
            .mint(100, randomness(MAX_COUNTER), 1, None)
            .expect("mint fixture");
        let mut generator = Generator::default();
        let earlier = generator
            .mint(200, randomness(12), 2, None)
            .expect("mint fixture");
        let revision = generator
            .mint(99, [0; 16], 1, Some(floor))
            .expect("mint fixture");
        assert!(earlier < revision);
        assert_eq!(timestamp_millis(revision), 200);
        assert_eq!(revision.as_bytes()[6..8], [0x80, 13]);
    }

    #[test]
    fn an_exhausted_revision_floor_is_refused_without_changing_process_state() {
        let floor = Generator::default()
            .mint(MAX_MILLIS, randomness(MAX_COUNTER), 1, None)
            .expect("mint fixture");
        let mut generator = Generator::default();
        let earlier = generator.mint(100, [0; 16], 1, None).expect("mint fixture");
        let previous = generator.previous;
        assert!(generator.mint(100, [0; 16], 1, Some(floor)).is_none());
        assert_eq!(generator.previous, previous);
        let following = generator.mint(100, [0; 16], 1, None).expect("mint fixture");
        assert!(earlier < following);
        assert_eq!(timestamp_millis(following), 100);
    }

    #[test]
    fn full_timestamp_range_is_representable() {
        let mut generator = Generator::default();
        for millis in [0, MAX_MILLIS] {
            let id = generator
                .mint(millis, [0; 16], 0, None)
                .expect("mint fixture");
            assert_eq!(
                created_at(id).unix_timestamp_nanos(),
                i128::from(millis) * 1_000_000
            );
        }
    }

    #[test]
    fn clock_outside_timestamp_range_is_refused() {
        assert!(
            Generator::default()
                .mint(MAX_MILLIS + 1, [0; 16], 0, None)
                .is_none()
        );
    }

    #[test]
    fn exhausted_timestamp_range_is_refused() {
        let mut generator = Generator::default();
        assert!(
            generator
                .mint(MAX_MILLIS, randomness(MAX_COUNTER), 0, None)
                .is_some()
        );
        assert!(generator.mint(MAX_MILLIS, [0; 16], 0, None).is_none());
    }

    #[test]
    fn consecutive_calls_across_stores_are_ordered() {
        let ids: Vec<_> = [u16::MAX, 0, 7, 3]
            .into_iter()
            .map(new_memory_uuid)
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn concurrent_calls_share_one_order_across_store_numbers() {
        let results: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|store| {
                    scope.spawn(move || {
                        let ids: Vec<_> = (0..256).map(|_| new_memory_uuid(store)).collect();
                        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
                        assert!(ids.iter().all(|id| memory_store_number(*id) == store));
                        ids
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().expect("minting thread"))
                .collect()
        });
        let mut unique = results;
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 8 * 256);
    }
}
