# Agents

This page is the compact operating ritual for an agent using Proxiima. The
running host is authoritative for available actions and resources: read
`proxiima://how-to` for current guidance and discover the catalog with
`tools/list`, `proxiima://tools`, or `/v1/openapi.json`. Those surfaces can
change with the host build, so this page does not copy their schemas. See the
[`Proxiima.ToolSurface` ledger](ledger.md#tool-surface).

## Session ritual

1. **Discover first.** Read `proxiima://how-to`, then inspect the live catalog.
   This is a judgment call: do it because a prose page cannot describe a
   particular deployment's capabilities; for a self-contained answer, discovery
   adds no value.
2. **Recall before work.** Query owner-scoped memory for the task and its
   constraints before changing files or taking an external action. This is a
   judgment call: recall is useful when prior decisions could change the
   action; skip it for a self-contained one-line answer.
3. **Separate observation from interpretation.** Admit external observations
   as Facts. Derive an Abstraction or Perspective only when the typed payload
   and declared inputs support it. The core write contract enforces layering
   and ownership. See [`Proxiima.Memory`](ledger.md#memory).
4. **Write only through the host contract.** Use the discovered tool or host
   API, never direct storage access. Authorization is resolved by the host;
   caller-supplied owner roles are not accepted by the core boundary.
5. **Declare inputs through the write contract.** No tool writes a connection.
   The host supplies read pins; there is nothing to pass. See
   [`Proxiima.Edges`](ledger.md#edges).
6. **Consolidate at a natural break.** If a durable pattern or decision was
   learned, write the smallest typed memory that can be retrieved later. This
   is a judgment call: do not record transient narration or duplicate an
   existing Fact.
7. **Verify the effect.** Re-query the result and inspect the host response.
   The operation's transaction and response are the evidence. A previous
   read cannot verify a later write.

## Fact, interpretation, and action

| Situation | Use | Why |
|---|---|---|
| External event or observed result | Fact admission | Records what entered through a source |
| A decision the user made, or a new rule or change of their own | `core_decide`, in the turn it is made | Keeps the exact sentences of the choice and its reason |
| A decision others should follow | `core_preview_share`, let the user tick the sentences, then `core_share` `share` | The group reads the ticked sentences and only counts the others |
| Pattern over admitted material | Abstraction derivation | Makes inputs and re-derivation explicit |
| Causal or situated interpretation | Perspective derivation | Keeps claims in the interpretation layer |
| Desired future state | Goal write | [`Proxiima.Goals`](ledger.md#goals) |
| Host-side effect | Host action/tool | Effects belong to the host boundary |

## Do not

- Do not infer authorization from an owner string, organization, Self, or a
  caller-provided role; the host resolves `OwnerRef`.
- Do not work around the
  [principles](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/Principles.lean);
  each names what upholds it at runtime.
- Do not copy the runtime catalog, settings table, defaults, or database schema
  into an agent prompt. Link to the live catalog, [Configuration](configuration.md),
  rustdoc, or migrations respectively.
- Do not present an inference as an observation. Name the source and the
  transformation that produced the claim.

## Durable memory at the end

At a natural break, ask:

```text
What changed in the world?
What did I infer from it?
Which decision or constraint should survive this session?
```

Store only the answer that is useful for a future owner-scoped recall. If no
answer is durable, leave the graph unchanged. The concepts and live host
catalog provide the memory boundary and available operations.
