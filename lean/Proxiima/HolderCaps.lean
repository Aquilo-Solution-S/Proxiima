/-! # Holder caps -/

namespace Proxiima.HolderCaps

/-- The kind of owner whose space holds a memory. -/
inductive SpaceKind where
  | personal
  | group
  deriving DecidableEq

/-- Whether the writer of a series' current version is a registered person with a role in the group, read from the flat role projection, so a member of a group below counts as a member above; a role held by an id that is no registered person is no role here. -/
inductive WriterRole where
  | member
  | notMember
  deriving DecidableEq

/-- Whether the host named an account for the group. -/
inductive GroupAccount where
  | named
  | unnamed
  deriving DecidableEq

/-- Whom a live memory counts against. -/
inductive Holder where
  /-- The person whose own space holds it. -/
  | spaceOwner
  /-- The writer of the series' current version. -/
  | writer
  /-- The person the host named as the group's account. -/
  | account
  /-- No one: the group names no account. -/
  | nobody
  deriving DecidableEq

/-- A person's own space counts against that person whoever wrote. In a group a series counts against the writer of its current version while the writer has a role there, and otherwise against the group's account: a departed member, a writer that is a group and one that is no registered owner alike. A revision moves the series to the reviser (`Proxiima.Identity.versionWriter`). -/
def holderOf : SpaceKind → WriterRole → GroupAccount → Holder
  | .personal, .member, .named | .personal, .member, .unnamed
  | .personal, .notMember, .named | .personal, .notMember, .unnamed => .spaceOwner
  | .group, .member, .named | .group, .member, .unnamed => .writer
  | .group, .notMember, .named => .account
  | .group, .notMember, .unnamed => .nobody

/-- A write to the direct membership row of a person in a group. -/
inductive AdminRowWrite where
  /-- Deleting the person's direct `admin` row, or replacing it with a lower relation. -/
  | endOrLowerAdmin
  /-- Any other row write. -/
  | other
  deriving DecidableEq

/-- An account holds a direct `admin` row in its group: the host names one only among them, and while a person is the account, ending or lowering that row is refused, both by the name `group_account_admin`, so no edit of a role moves a count. Naming another account first, or clearing it, lets the row write through. -/
def adminRowWriteAdmitted : (isAccount : Bool) → AdminRowWrite → Bool
  | true, .endOrLowerAdmin => false
  | true, .other | false, .endOrLowerAdmin | false, .other => true

/-- A change of one holder's or one space's cap. -/
inductive CapChange where
  /-- The store's first cap, of a holder or a space. -/
  | firstCap
  /-- A cap set while another holder or space has one. -/
  | furtherCap
  /-- Lifting the store's last cap. -/
  | lastLift
  /-- Lifting a cap while another holder or space keeps one. -/
  | furtherLift
  deriving DecidableEq

/-- What a cap change does to the counters. -/
inductive CounterWork where
  /-- Count the whole store, with every write excluded. -/
  | census
  | none
  /-- Delete every counter. -/
  | dropCounters
  deriving DecidableEq

/-- A store with no cap writes no counter; a capped store keeps counters per space and writer and a total per space, so a write costs two counter updates whatever its holder holds. The store's first cap counts the store and its last lift drops the counters, with the transaction's own notes of them. Every cap change holds the cap regime exclusively, so a census never runs beside a write that saw an uncapped store and no cap changes between a write's reconcile and its check. -/
def counterWork : CapChange → CounterWork
  | .firstCap => .census
  | .furtherCap | .furtherLift => .none
  | .lastLift => .dropCounters

/-- The locks a memory write takes at commit, in order. -/
inductive WriteLock where
  /-- The cap regime, shared. -/
  | capRegime
  /-- The series' head row, so two reconciles of one series run one after the other. -/
  | series
  /-- The group tree of each space the series is in or leaves, shared: membership writers and the naming of an account hold it exclusively, so who holds the transaction's own series cannot change between its check and its commit. -/
  | spaceTree
  /-- The counters: the total of each space the series leaves or enters, in id order, before its pairs and blobs, so two changes in one space wait on its total and never on each other; then a note of the change for the check. -/
  | counters
  /-- At the check, once for the transaction: each capped holder it raised, resolved then, exclusively and in id order. A change of roles and the naming of an account hold the holders they move counts between, so what the check reads of a holder cannot change before the commit. -/
  | holders
  /-- The commit-time check of each holder the transaction raised. -/
  | check
  deriving DecidableEq

/-- Every memory write takes its locks in this order. -/
def writeLockOrder : List WriteLock := [.capRegime, .series, .spaceTree, .counters, .holders, .check]

/-- The locks a host's call that changes several membership rows at once takes before its first row changes: an emptying of a group, whose members, subgroups and account go in one call, and a move of a group from its parent to another. -/
inductive BatchLock where
  /-- The trees the rows sit in, and the tree a move enters, in id order. -/
  | tree
  /-- The owner kind of each direct member and subgroup an emptying ends, or of the moved group and the group it enters, in id order. -/
  | ownerKinds
  /-- The role projection key of each person with a role in the emptied or moved group, in id order. -/
  | projections
  /-- In one batch in id order: each of those people as a holder, and the account of every group they hold a role in before or after the change, which it moves counts between. -/
  | holders
  /-- The member rows, the subgroup edges and the account, which take no new key. -/
  | rows
  deriving DecidableEq

/-- A batch takes every key its row changes need, a kind at a time in this order, before the first row changes. One row change after another would take each one's keys a batch at a time: holding one person as a holder, it would wait for the next, while a writer whose one edge names both in the other order holds the next and waits for the first. A move would hold its people while it waits for the accounts of the groups it enters. -/
def batchLockOrder : List BatchLock := [.tree, .ownerKinds, .projections, .holders, .rows]

/-- The index ranges a holder's holdings are read from; none grows with memories or with departed writers. -/
inductive HoldingRange where
  /-- The total of the holder's own space. -/
  | ownSpace
  /-- The counters of the holder as a writer, in groups where they have a role. -/
  | asMember
  /-- Each group the holder is the account of: its total minus the counters of its current members. -/
  | asAccount
  deriving DecidableEq

/-- A holder's holdings are the sum of the three ranges. -/
def holdingRanges : List HoldingRange := [.ownSpace, .asMember, .asAccount]

/-- What a file's bytes are charged to. -/
inductive ByteCharge where
  /-- Each space and writer whose live memories cite it, once per pair. -/
  | perSpaceAndWriter
  /-- Once per holder. -/
  | perHolder
  deriving DecidableEq

/-- A file cited by two writers in one space is charged to each pair, so a departure moves bytes as it moves memories and a space's total is the sum of its pairs. -/
def byteCharge : ByteCharge := .perSpaceAndWriter

/-- How a transaction's events reached one holder. -/
inductive HolderEvent where
  /-- A new version, a restore, a transfer in or a repointed file. -/
  | adds
  /-- A forget, an erase, a handle move, a repointed head, or anything a schema evolution writes. -/
  | settles
  deriving DecidableEq

/-- The commit-time check refuses a holder only when the transaction added for it, its own changes raised the holder's count, and the holder ends over the cap; a holder over a lowered cap can still shrink, and a departure that puts an account over its cap refuses its next adding write and no forget. A space cap, which bounds the live memories one space holds whoever holds them, refuses a capped space by the same rule, read from the space's total. The check takes no lock for it: the transaction holds that total since its `counters` step, so concurrent writers of one space count one after the other and a batch is counted whole, and neither leaves a space over its cap. -/
def holderCapRefuses : HolderEvent → (raised : Bool) → (overCap : Bool) → Bool
  | .adds, true, true => true
  | .adds, true, false | .adds, false, true | .adds, false, false
  | .settles, true, true | .settles, true, false
  | .settles, false, true | .settles, false, false => false

/-- Who commits a transaction that changed what a holder holds. -/
inductive CommittedBy where
  /-- The engine's own commit, and a host's that goes through `commit_with_holder_caps`. -/
  | theEnginesCommit
  /-- A host's own commit of its own transaction. -/
  | theHostsOwnCommit
  deriving DecidableEq

/-- What a commit does with what a holder holds. -/
structure CommitDoes where
  /-- The counters follow the rows. -/
  counts : Bool
  /-- A holder the transaction raised and leaves over its cap is refused. -/
  refusesOverCap : Bool
  deriving DecidableEq

/-- The counters follow the rows at every commit; only the engine's commit refuses. A host that redoes a state it had already accepted commits it itself: the holder then stands over its cap as after a departure, and its next adding write is refused. -/
def commitDoes : CommittedBy → CommitDoes
  | .theEnginesCommit => { counts := true, refusesOverCap := true }
  | .theHostsOwnCommit => { counts := true, refusesOverCap := false }

/-- Whoever commits, the counters equal what the rows hold. -/
theorem every_commit_counts : ∀ by_, (commitDoes by_).counts = true := by
  intro by_; cases by_ <;> rfl

/-- A host that commits its own transaction is refused by no cap. -/
theorem a_hosts_own_commit_refuses_nothing :
    (commitDoes .theHostsOwnCommit).refusesOverCap = false := rfl

end Proxiima.HolderCaps
