#[macro_export]
macro_rules! pg_sidecar_row_ty {
    (uuid) => {
        $crate::__private::uuid::Uuid
    };
    (uuid_array) => {
        ::std::vec::Vec<$crate::__private::uuid::Uuid>
    };
    (opt_uuid) => {
        ::std::option::Option<$crate::__private::uuid::Uuid>
    };
    (text) => {
        ::std::string::String
    };
    (opt_text) => {
        ::std::option::Option<::std::string::String>
    };
    (text_array) => {
        ::std::vec::Vec<::std::string::String>
    };
    (decimal) => {
        $crate::__private::rust_decimal::Decimal
    };
    (opt_decimal) => {
        ::std::option::Option<$crate::__private::rust_decimal::Decimal>
    };
    (naive_date) => {
        $crate::__private::time::Date
    };
    (opt_naive_date) => {
        ::std::option::Option<$crate::__private::time::Date>
    };
    (jsonb) => {
        $crate::__private::serde_json::Value
    };
    (opt_jsonb) => {
        ::std::option::Option<$crate::__private::serde_json::Value>
    };
    (bool) => {
        bool
    };
    (i16) => {
        i16
    };
    (i32) => {
        i32
    };
    (opt_i32) => {
        ::std::option::Option<i32>
    };
    (i64) => {
        i64
    };
    (f32) => {
        f32
    };
    (timestamptz) => {
        $crate::__private::time::OffsetDateTime
    };
    (opt_timestamptz) => {
        ::std::option::Option<$crate::__private::time::OffsetDateTime>
    };
    (bytea32) => {
        ::std::vec::Vec<u8>
    };
    (u32_as_i32) => {
        i32
    };
    (opt_u32_as_i32) => {
        ::std::option::Option<i32>
    };
    (u32_as_i32_saturating) => {
        i32
    };
    (u32_as_i64) => {
        i64
    };
    (opt_u32_as_i64) => {
        ::std::option::Option<i64>
    };
    (u64_as_i64) => {
        i64
    };
    (opt_u64_as_i64) => {
        ::std::option::Option<i64>
    };
    (u64_as_i64_saturating) => {
        i64
    };
    (enum { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }) => {
        ::std::string::String
    };
    (enum_copy { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }) => {
        ::std::string::String
    };
}

#[macro_export]
macro_rules! pg_sidecar_cast {
    (decimal) => {
        ::std::option::Option::Some("numeric")
    };
    (opt_decimal) => {
        ::std::option::Option::Some("numeric")
    };
    (naive_date) => {
        ::std::option::Option::Some("date")
    };
    (opt_naive_date) => {
        ::std::option::Option::Some("date")
    };
    (jsonb) => {
        ::std::option::Option::Some("jsonb")
    };
    (opt_jsonb) => {
        ::std::option::Option::Some("jsonb")
    };
    (enum { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }) => {
        ::std::option::Option::Some($pg_type)
    };
    (enum_copy { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }) => {
        ::std::option::Option::Some($pg_type)
    };
    ($kind:ident) => {
        ::std::option::Option::None
    };
}

/// Per-column SELECT expression for the batch read. Enum-typed columns are a
/// PG enum on the read side, so they must be cast back to `text` (aliased to
/// the column name) for the `String`-typed `FromRow` decode; all other kinds
/// select the bare column.
#[macro_export]
macro_rules! pg_sidecar_select_col {
    (
        (enum { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }),
        $column:ident
    ) => {
        ::std::concat!(
            ::std::stringify!($column),
            "::text AS ",
            ::std::stringify!($column)
        )
    };
    (
        (enum_copy { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }),
        $column:ident
    ) => {
        ::std::concat!(
            ::std::stringify!($column),
            "::text AS ",
            ::std::stringify!($column)
        )
    };
    ((decimal), $column:ident) => {
        ::std::stringify!($column)
    };
    ((opt_decimal), $column:ident) => {
        ::std::stringify!($column)
    };
    ((naive_date), $column:ident) => {
        ::std::stringify!($column)
    };
    ((opt_naive_date), $column:ident) => {
        ::std::stringify!($column)
    };
    ((jsonb), $column:ident) => {
        ::std::stringify!($column)
    };
    ((opt_jsonb), $column:ident) => {
        ::std::stringify!($column)
    };
    (($other:tt), $column:ident) => {
        ::std::stringify!($column)
    };
}

#[macro_export]
macro_rules! pg_sidecar_bind {
    ((uuid), $self:ident, $field:ident) => {
        $self.$field
    };
    ((uuid_array), $self:ident, $field:ident) => {
        &$self.$field
    };
    ((opt_uuid), $self:ident, $field:ident) => {
        $self.$field
    };
    ((text), $self:ident, $field:ident) => {
        &$self.$field
    };
    ((opt_text), $self:ident, $field:ident) => {
        $self.$field.as_deref()
    };
    ((text_array), $self:ident, $field:ident) => {
        &$self.$field
    };
    ((decimal), $self:ident, $field:ident) => {
        $self.$field
    };
    ((opt_decimal), $self:ident, $field:ident) => {
        $self.$field
    };
    ((naive_date), $self:ident, $field:ident) => {
        $self.$field
    };
    ((opt_naive_date), $self:ident, $field:ident) => {
        $self.$field
    };
    ((jsonb), $self:ident, $field:ident) => {
        &$self.$field
    };
    ((opt_jsonb), $self:ident, $field:ident) => {
        $self.$field.as_ref()
    };
    ((bool), $self:ident, $field:ident) => {
        $self.$field
    };
    ((i16), $self:ident, $field:ident) => {
        $self.$field
    };
    ((i32), $self:ident, $field:ident) => {
        $self.$field
    };
    ((opt_i32), $self:ident, $field:ident) => {
        $self.$field
    };
    ((i64), $self:ident, $field:ident) => {
        $self.$field
    };
    ((f32), $self:ident, $field:ident) => {
        $self.$field
    };
    ((timestamptz), $self:ident, $field:ident) => {
        $self.$field
    };
    ((opt_timestamptz), $self:ident, $field:ident) => {
        $self.$field
    };
    ((bytea32), $self:ident, $field:ident) => {
        $self.$field.to_vec()
    };
    ((u32_as_i32), $self:ident, $field:ident) => {
        <::std::primitive::i32 as ::std::convert::TryFrom<_>>::try_from($self.$field).map_err(
            |err| {
                $crate::core::StorageError::ConstraintViolation(::std::format!(
                    "{} out of range: {err}",
                    ::std::stringify!($field)
                ))
            },
        )?
    };
    ((opt_u32_as_i32), $self:ident, $field:ident) => {
        $self
            .$field
            .map(<::std::primitive::i32 as ::std::convert::TryFrom<_>>::try_from)
            .transpose()
            .map_err(|err| {
                $crate::core::StorageError::ConstraintViolation(::std::format!(
                    "{} out of range: {err}",
                    ::std::stringify!($field)
                ))
            })?
    };
    ((u32_as_i32_saturating), $self:ident, $field:ident) => {
        <::std::primitive::i32 as ::std::convert::TryFrom<_>>::try_from($self.$field)
            .unwrap_or(::std::primitive::i32::MAX)
    };
    ((u32_as_i64), $self:ident, $field:ident) => {
        ::std::primitive::i64::from($self.$field)
    };
    ((opt_u32_as_i64), $self:ident, $field:ident) => {
        $self.$field.map(::std::primitive::i64::from)
    };
    ((u64_as_i64), $self:ident, $field:ident) => {
        <::std::primitive::i64 as ::std::convert::TryFrom<_>>::try_from($self.$field).map_err(
            |err| {
                $crate::core::StorageError::ConstraintViolation(::std::format!(
                    "{} out of range: {err}",
                    ::std::stringify!($field)
                ))
            },
        )?
    };
    ((opt_u64_as_i64), $self:ident, $field:ident) => {
        $self
            .$field
            .map(<::std::primitive::i64 as ::std::convert::TryFrom<_>>::try_from)
            .transpose()
            .map_err(|err| {
                $crate::core::StorageError::ConstraintViolation(::std::format!(
                    "{} out of range: {err}",
                    ::std::stringify!($field)
                ))
            })?
    };
    ((u64_as_i64_saturating), $self:ident, $field:ident) => {
        <::std::primitive::i64 as ::std::convert::TryFrom<_>>::try_from($self.$field)
            .unwrap_or(::std::primitive::i64::MAX)
    };
    (
        (
            enum { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }
        ),
        $self:ident,
        $field:ident
    ) => {
        $to_str(&$self.$field)
    };
    (
        (
            enum_copy { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }
        ),
        $self:ident,
        $field:ident
    ) => {
        $to_str($self.$field)
    };
}

#[macro_export]
macro_rules! pg_sidecar_decode {
    ((uuid), $row:ident, $field:ident) => {
        $row.$field
    };
    ((uuid_array), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_uuid), $row:ident, $field:ident) => {
        $row.$field
    };
    ((text), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_text), $row:ident, $field:ident) => {
        $row.$field
    };
    ((text_array), $row:ident, $field:ident) => {
        $row.$field
    };
    ((decimal), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_decimal), $row:ident, $field:ident) => {
        $row.$field
    };
    ((naive_date), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_naive_date), $row:ident, $field:ident) => {
        $row.$field
    };
    ((jsonb), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_jsonb), $row:ident, $field:ident) => {
        $row.$field
    };
    ((bool), $row:ident, $field:ident) => {
        $row.$field
    };
    ((i16), $row:ident, $field:ident) => {
        $row.$field
    };
    ((i32), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_i32), $row:ident, $field:ident) => {
        $row.$field
    };
    ((i64), $row:ident, $field:ident) => {
        $row.$field
    };
    ((f32), $row:ident, $field:ident) => {
        $row.$field
    };
    ((timestamptz), $row:ident, $field:ident) => {
        $row.$field
    };
    ((opt_timestamptz), $row:ident, $field:ident) => {
        $row.$field
    };
    ((bytea32), $row:ident, $field:ident) => {
        $crate::sidecars::bytes32(&$row.$field, ::std::stringify!($field))?
    };
    ((u32_as_i32), $row:ident, $field:ident) => {
        $crate::sidecars::int_to_u32($row.$field, ::std::stringify!($field))?
    };
    ((opt_u32_as_i32), $row:ident, $field:ident) => {
        $row.$field
            .map(|value| $crate::sidecars::int_to_u32(value, ::std::stringify!($field)))
            .transpose()?
    };
    ((u32_as_i32_saturating), $row:ident, $field:ident) => {
        $crate::sidecars::int_to_u32($row.$field, ::std::stringify!($field))?
    };
    ((u32_as_i64), $row:ident, $field:ident) => {
        <::std::primitive::u32 as ::std::convert::TryFrom<_>>::try_from($row.$field).map_err(
            |err| {
                $crate::core::StorageError::Internal(::std::format!(
                    "invalid {}: {err}",
                    ::std::stringify!($field)
                ))
            },
        )?
    };
    ((opt_u32_as_i64), $row:ident, $field:ident) => {
        $row.$field
            .map(|value| {
                <::std::primitive::u32 as ::std::convert::TryFrom<_>>::try_from(value).map_err(
                    |err| {
                        $crate::core::StorageError::Internal(::std::format!(
                            "invalid {}: {err}",
                            ::std::stringify!($field)
                        ))
                    },
                )
            })
            .transpose()?
    };
    ((u64_as_i64), $row:ident, $field:ident) => {
        $crate::sidecars::int_to_u64($row.$field, ::std::stringify!($field))?
    };
    ((opt_u64_as_i64), $row:ident, $field:ident) => {
        $row.$field
            .map(|value| $crate::sidecars::int_to_u64(value, ::std::stringify!($field)))
            .transpose()?
    };
    ((u64_as_i64_saturating), $row:ident, $field:ident) => {
        $crate::sidecars::int_to_u64($row.$field, ::std::stringify!($field))?
    };
    (
        (
            enum { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }
        ),
        $row:ident,
        $field:ident
    ) => {
        ($from_str)($row.$field.as_str())?
    };
    (
        (
            enum_copy { to_str: $to_str:path, pg_type: $pg_type:literal, from_str: $from_str:expr }
        ),
        $row:ident,
        $field:ident
    ) => {
        ($from_str)($row.$field.as_str())?
    };
}

#[macro_export]
macro_rules! pg_sidecar_payload {
    (@wrap Fact, $payload:expr) => {
        $crate::core::SidecarPayload::fact($payload)
    };
    (@wrap Abstraction, $payload:expr) => {
        $crate::core::SidecarPayload::abstraction($payload)
    };
    (@wrap Perspective, $payload:expr) => {
        $crate::core::SidecarPayload::perspective($payload)
    };
    ($payload_ty:path, $kind:expr, $payload:expr, [$($payload_kind:ident),+ $(,)?]) => {{
        match $kind {
            $(
                $crate::core::verbs::schema::PayloadKind::$payload_kind => {
                    ::std::result::Result::Ok($crate::pg_sidecar_payload!(@wrap $payload_kind, $payload))
                }
            )+
            other => ::std::result::Result::Err($crate::core::StorageError::ConstraintViolation(::std::format!(
                "payload kind {other:?} is not valid for {}",
                ::std::any::type_name::<$payload_ty>(),
            ))),
        }
    }};
}

/// Resolve `pg_sidecar!` owner tokens to [`SidecarOwnerMode`].
///
/// Internal to `pg_sidecar!`. Accepts `owner_pinned: true|false`, `owner:
/// follows|pinned`, neither (→ None), and refuses both in one invocation.
#[macro_export]
#[doc(hidden)]
macro_rules! __sidecar_owner_mode {
    () => {
        $crate::sidecars::SidecarOwnerMode::None
    };
    (owner_pinned: true $(,)?) => {
        $crate::sidecars::SidecarOwnerMode::Pinned
    };
    (owner_pinned: false $(,)?) => {
        $crate::sidecars::SidecarOwnerMode::None
    };
    (owner: follows $(,)?) => {
        $crate::sidecars::SidecarOwnerMode::Follows
    };
    (owner: pinned $(,)?) => {
        $crate::sidecars::SidecarOwnerMode::Pinned
    };
    (owner_pinned: $p:literal, owner: $m:ident $(,)?) => {
        ::std::compile_error!("pg_sidecar!: set owner_pinned: or owner:, not both")
    };
    (owner: $m:ident, owner_pinned: $p:literal $(,)?) => {
        ::std::compile_error!("pg_sidecar!: set owner_pinned: or owner:, not both")
    };
    (owner: $m:ident $(,)?) => {
        ::std::compile_error!("pg_sidecar!: unknown owner mode; expected `follows` or `pinned`")
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! __sidecar_fork_policy {
    () => {
        $crate::sidecars::ForkPolicy::Refuse
    };
    (copy) => {
        $crate::sidecars::ForkPolicy::Copy
    };
    (refuse) => {
        $crate::sidecars::ForkPolicy::Refuse
    };
    ($unknown:ident) => {
        ::std::compile_error!("pg_sidecar!: fork must be copy or refuse")
    };
}

/// Connect the fields of a payload to the columns of its sidecar table.
///
/// Use it for a payload that has one row for each memory. It writes the insert
/// and the read, as the `PgMemorySidecar` and `PgMemoryPayload` impls. Import it
/// as `proxiima_spiice::pg_sidecar` or `proxiima::spiice::pg_sidecar`.
///
/// # Arguments
///
/// Write them in this order.
///
/// - `payload`: your payload struct. List every one of its fields in `fields`.
/// - `row`: a name for a private struct that the macro creates.
/// - `kinds`: a list in brackets of what the payload is, such as `[Fact]`. It
///   can name more than one of `Fact`, `Abstraction` and `Perspective`.
/// - `table`: the sidecar table, with its schema.
/// - `key`: the `uuid` column that holds the memory `t`.
/// - `owner_pinned: true` or `owner: follows`: optional, for a table with an
///   `owner_id` column. See "Build a spiice" in the guide.
/// - `fork: copy`: optional. It allows an independent copy of the memory.
/// - `fields`: one `field => column: (kind)` for each field. The macro writes
///   the field to that column and reads it from there, so the two names can
///   differ. The column name goes into SQL without quotes, so PostgreSQL
///   ignores its case. A `KeyField`, a search column, a tag column and an
///   embedding column name the column too, not the field.
///
/// # Column kinds
///
/// The migration creates the column with the SQL type. Your struct declares the
/// field with the Rust type. `Uuid`, `Decimal`, `Date`, `OffsetDateTime` and
/// `Value` come from the crates `uuid`, `rust_decimal`, `time` and `serde_json`.
/// Add the ones you use to your own dependencies.
///
/// | Kind | SQL type | Rust type |
/// |---|---|---|
/// | `(uuid)` | `uuid` | `Uuid` |
/// | `(opt_uuid)` | `uuid` | `Option<Uuid>` |
/// | `(uuid_array)` | `uuid[]` | `Vec<Uuid>` |
/// | `(text)` | `text` | `String` |
/// | `(opt_text)` | `text` | `Option<String>` |
/// | `(text_array)` | `text[]` | `Vec<String>` |
/// | `(bool)` | `boolean` | `bool` |
/// | `(i16)` | `smallint` | `i16` |
/// | `(i32)` | `integer` | `i32` |
/// | `(opt_i32)` | `integer` | `Option<i32>` |
/// | `(i64)` | `bigint` | `i64` |
/// | `(f32)` | `real` | `f32` |
/// | `(decimal)` | `numeric` | `Decimal` |
/// | `(opt_decimal)` | `numeric` | `Option<Decimal>` |
/// | `(u32_as_i32)` | `integer` | `u32` |
/// | `(opt_u32_as_i32)` | `integer` | `Option<u32>` |
/// | `(u32_as_i32_saturating)` | `integer` | `u32` |
/// | `(u32_as_i64)` | `bigint` | `u32` |
/// | `(opt_u32_as_i64)` | `bigint` | `Option<u32>` |
/// | `(u64_as_i64)` | `bigint` | `u64` |
/// | `(opt_u64_as_i64)` | `bigint` | `Option<u64>` |
/// | `(u64_as_i64_saturating)` | `bigint` | `u64` |
/// | `(naive_date)` | `date` | `Date` |
/// | `(opt_naive_date)` | `date` | `Option<Date>` |
/// | `(timestamptz)` | `timestamptz` | `OffsetDateTime` |
/// | `(opt_timestamptz)` | `timestamptz` | `Option<OffsetDateTime>` |
/// | `(jsonb)` | `jsonb` | `Value` |
/// | `(opt_jsonb)` | `jsonb` | `Option<Value>` |
/// | `(bytea32)` | `bytea` | `[u8; 32]` |
/// | `(enum { … })` | the type in `pg_type` | your enum |
/// | `(enum_copy { … })` | the type in `pg_type` | your `Copy` enum |
///
/// ## Optional columns
///
/// A kind that starts with `opt_` takes an `Option`. `None` writes SQL `NULL`,
/// so the column must allow `NULL`. Declare every other column `NOT NULL`: the
/// read fails on a `NULL`.
///
/// `bool`, `i16`, `i64`, `f32`, the arrays, `bytea32`, the `_saturating` kinds
/// and the enums have no `opt_` kind.
///
/// In an `(opt_jsonb)` column, `None` is SQL `NULL` and `Some(Value::Null)` is
/// the JSON value `null`.
///
/// ## What a kind refuses
///
/// PostgreSQL has no unsigned integers, so the `u32` and `u64` kinds store a
/// signed one.
///
/// A refused read is a `StorageError::Internal`. An enum gives the error that
/// its `from_str` returns.
///
/// - `u32_as_i32`, `u64_as_i64` and their `opt_` forms refuse to write a value
///   that is too large for the column (`StorageError::ConstraintViolation`).
/// - The `_saturating` kinds do not refuse it. They write the largest value of
///   the column, and the original value is lost.
/// - `u32_as_i64` holds every `u32`.
/// - All of them refuse to read a negative value. The `u32` kinds also refuse to
///   read a value above `u32::MAX`.
/// - `bytea32` refuses to read a value that is not 32 bytes long.
/// - An enum refuses to read what its `from_str` refuses.
///
/// ## Enums
///
/// `enum` and `enum_copy` take three arguments, in this order, with no comma
/// after the last one:
///
/// - `to_str`: the path of a function that gives the label to store. `enum`
///   calls it with `&YourEnum`. `enum_copy` calls it with the value, so the enum
///   must be `Copy`.
/// - `pg_type`: the SQL type of the column. It is your PostgreSQL enum type with
///   its schema, or `"text"` for a `text` column.
/// - `from_str`: a function from `&str` to `Result<YourEnum, StorageError>`.
///
/// # Example
///
/// This table has an optional column, a date and an enum:
///
/// ```sql
/// CREATE TYPE my_spiice.task_status AS ENUM ('open', 'done');
/// CREATE TABLE my_spiice.task_filed_v1 (
///     t uuid PRIMARY KEY,
///     title text NOT NULL,
///     note text,
///     due date NOT NULL,
///     status my_spiice.task_status NOT NULL
/// );
/// ```
///
/// The migration must also call `install_sidecar` for the table. The guide shows
/// how.
///
/// Besides `use proxiima_spiice::{pg_sidecar, StorageError};`, the example
/// leaves out the payload's `FactPayload` and `PayloadProjection` impls and
/// their imports; "Build a spiice", section 1, shows them.
///
/// ```
/// # use proxiima_core::{
/// #     DurablePayload, DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay,
/// #     PayloadProjection, StorageError,
/// # };
/// # use proxiima_storage_pg::pg_sidecar;
/// #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
/// struct TaskFiledV1 {
///     title: String,
///     note: Option<String>,
///     due: time::Date,
///     status: Status,
/// }
///
/// #[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
/// enum Status {
///     Open,
///     Done,
/// }
///
/// impl Status {
///     fn as_str(&self) -> &'static str {
///         match self {
///             Self::Open => "open",
///             Self::Done => "done",
///         }
///     }
///
///     fn parse(label: &str) -> Result<Self, StorageError> {
///         match label {
///             "open" => Ok(Self::Open),
///             "done" => Ok(Self::Done),
///             other => Err(StorageError::Internal(format!("unknown status {other}"))),
///         }
///     }
/// }
/// # impl FactPayload for TaskFiledV1 {
/// #     const SCHEMA_ID: &'static str = "my-spiice/task-filed-v1";
/// #     const SCHEMA_VERSION: u32 = 1;
/// #     fn receipt_key(&self) -> Vec<u8> { Vec::new() }
/// #     fn render(&self) -> String { String::new() }
/// # }
/// # impl PayloadProjection for TaskFiledV1 {
/// #     const KEY_FIELDS: &'static [KeyField<Self>] = &[];
/// #     fn display(&self) -> PayloadDisplay { PayloadDisplay::default() }
/// #     fn durable(&self) -> Result<DurablePayload, String> {
/// #         Ok(DurablePayloadBuilder::new().finish())
/// #     }
/// # }
///
/// pg_sidecar! {
///     payload: TaskFiledV1,
///     row: TaskFiledRow,
///     kinds: [Fact],
///     table: "my_spiice.task_filed_v1",
///     key: t,
///     fields: {
///         title => title: (text),
///         note => note: (opt_text),
///         due => due: (naive_date),
///         status => status: (enum {
///             to_str: Status::as_str,
///             pg_type: "my_spiice.task_status",
///             from_str: Status::parse
///         }),
///     },
/// }
/// ```
#[macro_export]
macro_rules! pg_sidecar {
    (
        payload: $($payload_ty:ident)::+,
        row: $row_ty:ident,
        kinds: [$($payload_kind:ident),+ $(,)?],
        table: $table:literal,
        key: $key_column:ident,
        $(owner_pinned: $owner_pinned:literal,)?
        $(owner: $owner_mode:ident,)?
        $(fork: $fork_policy:ident,)?
        fields: {
            $(
                $field:ident => $column:ident : $column_kind:tt
            ),+ $(,)?
        } $(,)?
    ) => {
        impl $crate::sidecars::PgMemorySidecar for $($payload_ty)::+ {
            fn insert_memory_sidecar<'t>(
                &'t self,
                tx: &'t mut $crate::__private::sqlx::Transaction<'_, $crate::__private::sqlx::Postgres>,
                memory_id: $crate::core::MemoryId,
                permit: $crate::sidecars::SidecarInsertPermit,
            ) -> $crate::sidecars::PgSidecarFuture<'t> {
                ::std::boxed::Box::pin(async move {
                    <Self as $crate::sidecars::PgMemorySidecar>::insert_memory_sidecars(
                        &[(memory_id, self)],
                        tx,
                        permit,
                    )
                    .await
                })
            }

            fn insert_memory_sidecars<'t>(
                rows: &'t [($crate::core::MemoryId, &'t Self)],
                tx: &'t mut $crate::__private::sqlx::Transaction<'_, $crate::__private::sqlx::Postgres>,
                permit: $crate::sidecars::SidecarInsertPermit,
            ) -> $crate::sidecars::PgSidecarFuture<'t> {
                // `table` and the column names are macro literals the helper
                // checks as identifiers; every value is bound.
                ::std::boxed::Box::pin($crate::sidecars::insert_memory_sidecar_rows::<Self>(
                    tx,
                    rows,
                    permit,
                    $table,
                    const { &[$(
                        (::std::stringify!($column), $crate::pg_sidecar_cast! $column_kind),
                    )+] },
                    |query, row| {
                        ::std::result::Result::Ok(query
                            $(
                                .bind($crate::pg_sidecar_bind!($column_kind, row, $field))
                            )+)
                    },
                ))
            }
        }

        #[derive(Debug)]
        struct $row_ty {
            $key_column: $crate::__private::uuid::Uuid,
            $(
                $field: $crate::pg_sidecar_row_ty! $column_kind,
            )+
        }

        // Written out, not `#[derive(sqlx::FromRow)]`: the derive expands to
        // absolute `sqlx` paths a spiice depending only on `proxiima` cannot
        // resolve.
        impl<'r> $crate::__private::sqlx::FromRow<'r, $crate::__private::sqlx::postgres::PgRow>
            for $row_ty
        {
            fn from_row(
                row: &'r $crate::__private::sqlx::postgres::PgRow,
            ) -> ::std::result::Result<Self, $crate::__private::sqlx::Error> {
                ::std::result::Result::Ok(Self {
                    $key_column: $crate::__private::sqlx::Row::try_get(
                        row,
                        ::std::stringify!($key_column),
                    )?,
                    $(
                        // PostgreSQL names the result column in lower case.
                        $field: $crate::__private::sqlx::Row::try_get(
                            row,
                            ::std::stringify!($column).to_ascii_lowercase().as_str(),
                        )?,
                    )+
                })
            }
        }

        impl $crate::sidecars::PgMemoryPayload for $($payload_ty)::+ {
            const FORK: $crate::sidecars::ForkPolicy = $crate::__sidecar_fork_policy!($($fork_policy)?);
            const OWNER: $crate::sidecars::SidecarOwnerMode = $crate::__sidecar_owner_mode!(
                $(owner_pinned: $owner_pinned,)?
                $(owner: $owner_mode,)?
            );

            // The same token the two statements above splice: one macro
            // invocation emits the declaration and both readings of it, so
            // they cannot drift. Freeze then compares it to the contract's
            // `KeyShape::MemoryT { column }` for the same table.
            const MEMORY_KEY_COLUMN: &'static str = ::std::stringify!($key_column);

            fn load_batch<'t>(
                ctx: $crate::sidecars::PgSidecarReadCtx<'t>,
                kind: $crate::core::verbs::schema::PayloadKind,
                memory_ids: &'t [$crate::core::MemoryId],
            ) -> $crate::sidecars::PgMemoryPayloadBatchFuture<'t> {
                ::std::boxed::Box::pin(async move {
                    if memory_ids.is_empty() {
                        return ::std::result::Result::Ok(::std::vec::Vec::new());
                    }
                    let columns = &[$($crate::pg_sidecar_select_col!($column_kind, $column)),+];
                    let rows = if <Self as $crate::sidecars::PgMemoryPayload>::OWNER.is_pinned() {
                        let sql = $crate::sidecars::memory_select_batch_owner_pinned_sql(
                            $table,
                            ::std::stringify!($key_column),
                            columns,
                        )?;
                        ctx.fetch_all_by_memory_ids_owner_pinned::<$row_ty>(sql, memory_ids).await?
                    } else {
                        // Follows and None hydrate like an ordinary sidecar:
                        // the row is reached through the memory, not the
                        // pinned owner-join.
                        let sql = $crate::sidecars::memory_select_batch_sql(
                            $table,
                            ::std::stringify!($key_column),
                            columns,
                        )?;
                        ctx.fetch_all_by_memory_ids::<$row_ty>(sql, memory_ids).await?
                    };
                    rows.into_iter()
                        .map(|row| {
                            let memory_id = $crate::core::MemoryId::new(row.$key_column);
                            let payload = $($payload_ty)::+ {
                                $(
                                    $field: $crate::pg_sidecar_decode!($column_kind, row, $field),
                                )+
                            };
                            ::std::result::Result::Ok((
                                memory_id,
                                $crate::pg_sidecar_payload!(
                                    $($payload_ty)::+,
                                    kind,
                                    payload,
                                    [$($payload_kind),+]
                                )?,
                            ))
                        })
                        .collect::<::std::result::Result<::std::vec::Vec<_>, $crate::core::StorageError>>()
                })
            }
        }
    };
}
