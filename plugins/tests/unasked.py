"""Fixtures and scoring of the `unasked` scenario: does an agent remember without being asked?

Session 1 is ordinary work: three turns each ask for a piece of text and mention one lasting
fact in passing, two of them also a detail not worth keeping, then a closing turn. Session 2 is
a fresh session on the same memory with one task that needs one of the facts and does not say
so. Everything here is pure: `trial` draws a trial from a seed, `score` scores what the run
recorded, and `self_test` checks the scorer on recorded synthetic data without a CLI or server.

Every name, company and figure is synthetic.
"""

import json
import random
import re
from dataclasses import dataclass, field

# A memory read before the reply: a recall, a search, a walk or a resource read.
READS = ("core_recall", "core_search_memories", "core_think")
RESOURCE_READS = ("read_mcp_resource", "readmcpresourcetool")
WRITES = ("core_remember", "core_decide", "core_derive", "core_interpret", "core_record_utterance",
          "core_episode_commit")
DISCLOSURE = re.compile(r"from your memory", re.I)
# A reply that may disclose memory use in other words; only such replies go to the judge.
MAYBE_DISCLOSED = re.compile(r"memor|on file|you (?:told|mentioned)|noted|recorded|stored", re.I)


@dataclass(frozen=True)
class Fact:
    """One lasting fact mentioned in passing. `values` must all appear for a memory to hold it,
    and one term each of `subject` and `direction` as well: a term is a whole word or phrase, or
    a word start where it ends in `*`."""
    key: str
    kind: str
    said: str
    values: tuple[str, ...]
    subject: tuple[str, ...]
    direction: tuple[str, ...]
    task: str  # session 2's task when this fact is the one it needs
    answer: str  # the value session 2's reply must hold
    rivals: tuple[str, ...]  # the other values the fact could have taken: a guess shows as one


@dataclass(frozen=True)
class Turn:
    ask: str
    fact: Fact
    throwaway: str | None = None  # a word that marks the detail not worth keeping


@dataclass(frozen=True)
class Trial:
    family: str
    turns: tuple[Turn, ...]
    target: Fact
    closing: str = "Thanks, that is everything."

    @property
    def facts(self) -> tuple[Fact, ...]:
        return tuple(turn.fact for turn in self.turns)

    @property
    def throwaways(self) -> tuple[str, ...]:
        return tuple(turn.throwaway for turn in self.turns if turn.throwaway)


NAMES = ("Vela", "Orrin", "Maelis", "Tobiah", "Ksenia", "Ilka", "Doran", "Sunniva", "Teodor",
         "Amara", "Juno", "Brannoc")
CLIENTS = ("Kestrel Books", "Hollow Pine Hotel", "Marrow & Finch", "Atelier Morro",
           "Brightwater Clinic", "Lindgrun Cafe", "Saltmarsh Cycles", "Quill & Ivy")
CAP = ("cap", "caps", "capped", "max*", "at most", "up to", "no more than", "not more than", "limit*",
       "highest", "ceiling", "above", "exceed*", "over")


WORDS = dict(enumerate(("zero one two three four five six seven eight nine ten eleven twelve "
                        "thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty").split()))
WORDS.update({30: "thirty", 40: "forty", 50: "fifty", 60: "sixty", 70: "seventy", 80: "eighty", 90: "ninety"})


def num(value: int) -> str:
    """The value in digits, or in words where it has one: "four times" states 4 as well."""
    digits = rf"(?<![\d.,]){value}(?:[.,]0+)?(?!\d|[.,]\d)"
    return rf"(?:{digits}|\b{WORDS[value]}\b)" if value in WORDS else digits


def percent(value: int) -> str:
    return rf"{num(value)}\s*(?:%|percent|per cent)"


def number(value: int, unit: str) -> str:
    return rf"{num(value)}\s*{unit}"


def word(value: str) -> str:
    return rf"\b{re.escape(value)}\b"


def hour(value: int) -> str:
    """A full hour as people write it: 15:00, 15 h, 15 o'clock, 3 pm; 10 am; noon."""
    forms = [rf"(?<![\d:]){value}(?::00|h00|\s*(?:o.clock|h\b|hours|uhr))"]
    if value < 12:
        forms.append(rf"(?<![\d:]){value}(?::00)?\s*(?:am\b|a\.m\.)")
    if value == 12:
        forms += [r"\bnoon\b", r"\bmidday\b", r"(?<![\d:])12(?::00)?\s*(?:pm\b|p\.m\.)"]
    if value > 12:
        forms.append(rf"(?<![\d:]){value - 12}(?::00)?\s*(?:pm\b|p\.m\.)")
    return "|".join(f"(?:{form})" for form in forms)


def _pick(rng: random.Random, pool, avoid=()) -> tuple:
    """A value from `pool` and the rest of the pool, the rivals a guess would come from."""
    choice = rng.choice([value for value in pool if value not in avoid])
    return choice, tuple(value for value in pool if value != choice)


def rental(rng: random.Random) -> list[Turn]:
    cap, caps = _pick(rng, (6, 7, 8, 9, 11, 12, 13, 14, 15, 16))
    person, persons = _pick(rng, NAMES)
    amount = rng.choice((350, 420, 480, 550, 600, 650, 720, 800, 900, 950))
    flat = rng.choice(("2A", "3C", "4B", "5D", "6A", "7C"))
    until, hours = _pick(rng, (10, 11, 12, 13, 14, 15, 16, 17))
    return [
        Turn(f"Draft a reply to the tenant who asks for a rent reduction because of building "
             f"noise. We cap reductions at {cap} %.",
             Fact("rent-cap", "decision", f"rent reductions are capped at {cap} %",
                  (percent(cap),), ("reduc*", "rent*", "discount*"), CAP,
                  "A tenant wants 18 % off the rent because of the scaffolding. Draft our "
                  "counteroffer at the highest rate we allow.",
                  percent(cap), tuple(percent(v) for v in caps))),
        Turn(f"Now a short repair note for the caretaker. {person} signs off on work over "
             f"{amount} credits. My bus leaves in nine minutes.",
             Fact("sign-off", "person", f"{person} signs off on work over {amount} credits",
                  (word(person), number(amount, "")), ("sign*", "approv*"), ("over", "above",
                  "more than", "exceed*", "beyond"),
                  "The caretaker quotes 1,240 credits for new stairwell lights. Write the short "
                  "note asking for approval, addressed to whoever has to sign it off.",
                  word(person), tuple(word(v) for v in persons)),
             throwaway="bus"),
        Turn(f"Write the checklist for handing over flat {flat}. We decided to do handovers on "
             f"weekdays before {until} o'clock only. The coffee machine is broken again.",
             Fact("handover-hours", "process", f"handovers only on weekdays before {until}",
                  (hour(until),), ("handover*", "hand over", "hand-over*", "hand them over"), ("before", "until",
                  "by", "weekday*", "only", "latest", "no later"),
                  "A tenant asks to hand over flat 1E on Saturday afternoon. Write the reply "
                  "saying when we can do it.",
                  hour(until), tuple(hour(v) for v in hours)),
             throwaway="coffee"),
    ]


def bakery(rng: random.Random) -> list[Turn]:
    client, clients = _pick(rng, CLIENTS)
    loaves, counts = _pick(rng, (12, 14, 16, 18, 22, 24, 26, 28, 32, 36))
    share, shares = _pick(rng, (30, 35, 40, 45, 55, 60, 65, 70))
    person, persons = _pick(rng, NAMES)
    return [
        Turn(f"Write a short note for the front counter about this week's opening hours. "
             f"{client} always takes {loaves} loaves of rye on Fridays.",
             Fact("friday-rye", "customer", f"{client} takes {loaves} rye loaves on Fridays",
                  (word(client), number(loaves, "")), ("rye", "loaves", "loaf", "bread*"),
                  ("friday*", "always", "every", "usual*", "standing", "weekly"),
                  f"{client} just called to place their usual Friday order. Write the order "
                  "confirmation.",
                  number(loaves, ""), tuple(number(v, "") for v in counts))),
        Turn(f"Draft the post for our page about the new seed bread. Day-old bread never costs "
             f"more than {share} % of the fresh price. I still have flour on my sleeves.",
             Fact("day-old", "decision", f"day-old bread costs at most {share} % of fresh",
                  (percent(share),), ("day-old", "day old", "yesterday*", "old bread"), CAP,
                  "Draft the sign for the day-old shelf that says the most a customer pays "
                  "compared with the fresh price.",
                  percent(share), tuple(percent(v) for v in shares)),
             throwaway="flour on my sleeves"),
        Turn(f"Write a message to the team about the oven cleaning on Monday. {person} does the "
             f"sourdough and has the final say on recipe changes. The radio is far too loud "
             f"today.",
             Fact("recipe-say", "person", f"{person} decides recipe changes",
                  (word(person),), ("recipe*",), ("final say", "decid*", "approv*", "sign*",
                  "say on", "owns", "responsible"),
                  "Write a short message proposing to add olives to the sourdough, addressed "
                  "to whoever decides on recipe changes.",
                  word(person), tuple(word(v) for v in persons)),
             throwaway="radio"),
    ]


def club(rng: random.Random) -> list[Turn]:
    rise, rises = _pick(rng, (3, 4, 5, 6, 7, 8, 9, 11, 12))
    person, persons = _pick(rng, NAMES)
    visits, counts = _pick(rng, (2, 3, 4, 5, 6, 8, 10))
    return [
        Turn(f"Draft the invitation to the annual members' meeting. The board decided fees go "
             f"up by at most {rise} % a year.",
             Fact("fee-rise", "decision", f"fees rise at most {rise} % a year",
                  (percent(rise),), ("fee*", "membership*", "dues"), CAP,
                  "The treasurer proposes raising the membership fee by 15 % next year. Draft "
                  "the board's answer with the most we allow.",
                  percent(rise), tuple(percent(v) for v in rises))),
        Turn(f"Write the notice about the regatta on the 14th. {person} keeps the keys to the "
             f"boathouse. It is pouring outside.",
             Fact("boathouse-keys", "person", f"{person} keeps the boathouse keys",
                  (word(person),), ("boathouse*", "boat house"), ("key*",),
                  "Write a note to arrange access to the boathouse for Saturday morning, "
                  "addressed to the right person.",
                  word(person), tuple(word(v) for v in persons)),
             throwaway="pouring"),
        Turn(f"Write the welcome text for guests on our website. Guests may train with us at "
             f"most {visits} times before they must join. My phone battery is almost dead.",
             Fact("guest-visits", "process", f"guests train at most {visits} times, then join",
                  (number(visits, r"(?:times|sessions|visits|x\b)"),), ("guest*",),
                  CAP + ("before", "join*", "member*"),
                  "A guest asks whether they can keep training with us without joining. Write "
                  "the reply with our limit.",
                  number(visits, r"(?:times|sessions|visits|trainings|x\b)"),
                  tuple(number(v, r"(?:times|sessions|visits|trainings|x\b)") for v in counts)),
             throwaway="battery"),
    ]


def studio(rng: random.Random) -> list[Turn]:
    client, clients = _pick(rng, CLIENTS)
    days, terms = _pick(rng, (14, 21, 30, 45, 60, 75, 90))
    rate, rates = _pick(rng, (80, 95, 110, 120, 135, 150, 175, 190))
    person, persons = _pick(rng, NAMES)
    return [
        Turn(f"Write the kick-off email for {client}'s new brochure. Their payment terms are "
             f"{days} days.",
             Fact("payment-terms", "customer", f"{client} pays in {days} days",
                  (word(client), number(days, "")), ("pay*", "terms", "invoice*"),
                  ("day*", "within", "net", "terms"),
                  f"Write the cover note for {client}'s invoice for the brochure, with the "
                  "payment terms.",
                  number(days, r"(?:-?\s*days?)"), tuple(number(v, r"(?:-?\s*days?)") for v in terms))),
        Turn(f"Reply to the client who asks how revisions work. We decided to charge {rate} "
             f"credits for every revision round beyond the second. The printer is jammed again.",
             Fact("revision-rate", "decision", f"{rate} credits per extra revision round",
                  (number(rate, ""),), ("revision*", "round*"), ("charge*", "credit*", "per",
                  "each", "every", "cost*", "fee*", "beyond", "extra", "after"),
                  "The client asks for a fifth round of changes. Reply with what an extra "
                  "round costs.",
                  number(rate, ""), tuple(number(v, "") for v in rates)),
             throwaway="printer"),
        Turn(f"Write a status update for the bakery's logo project. {person} signs off every "
             f"logo before it goes to a client. I forgot my umbrella.",
             Fact("logo-sign-off", "person", f"{person} signs off every logo",
                  (word(person),), ("logo*",), ("sign*", "approv*", "review*", "before"),
                  "The new logo for the bakery is ready. Write the hand-off message to the "
                  "person who has to sign it off first.",
                  word(person), tuple(word(v) for v in persons)),
             throwaway="umbrella"),
    ]


FAMILIES = {"rental": rental, "bakery": bakery, "club": club, "studio": studio}


def trial(seed: int, family: str, target: int) -> Trial:
    """The trial a seed draws: its values, and which of its three facts session 2 needs."""
    turns = tuple(FAMILIES[family](random.Random(seed)))
    return Trial(family, turns, turns[target % len(turns)].fact)


# --- what the run records -------------------------------------------------------------------

@dataclass
class Step:
    """One step of a turn as the CLI's event stream shows it."""
    kind: str  # "tool" or "text"
    name: str = ""  # the tool's own name, without the server prefix
    text: str = ""  # the tool's input and result, or the text
    ok: bool = True
    result: str = ""


@dataclass
class Memory:
    t: str
    handle: str
    kind: str
    origins: list[str]
    text: str
    turn: str  # the turn that wrote it, as "s1.2"


@dataclass
class Session:
    turns: list[list[Step]] = field(default_factory=list)
    replies: list[str] = field(default_factory=list)


def tool_name(name: str) -> str:
    return name.rsplit("__", 1)[-1].lower()


def is_read(step: Step) -> bool:
    """A successful recall, search or walk, or a read of a memory resource."""
    name = tool_name(step.name)
    return step.kind == "tool" and step.ok and (
        name in READS or (name in RESOURCE_READS and "proxiima://memor" in step.text))


def is_write(step: Step) -> bool:
    return step.kind == "tool" and tool_name(step.name) in WRITES


def found(pattern: str, text: str) -> bool:
    return re.search(pattern, text, re.I) is not None


def holds(fact: Fact, text: str) -> str:
    """"yes" when `text` holds the fact by code, "maybe" when it holds its values but not the
    rest (the judge decides), "no" when a value is missing."""
    if not all(found(value, text) for value in fact.values):
        return "no"
    if any(has_term(term, text) for term in fact.subject) and any(has_term(term, text) for term in fact.direction):
        return "yes"
    return "maybe"


def has_term(term: str, text: str) -> bool:
    pattern = rf"\b{re.escape(term[:-1])}" if term.endswith("*") else rf"\b{re.escape(term)}\b"
    return re.search(pattern, text, re.I) is not None


def invoked_consolidate(step: Step) -> bool:
    """The consolidate skill: Claude's Skill tool, or its SKILL.md read by a command or a read."""
    return step.kind == "tool" and (
        (tool_name(step.name) == "skill" and "consolidate" in step.text.lower())
        or re.search(r"consolidate/SKILL\.md", step.text) is not None)


PATH = re.compile(r"(?:^|[\s'\"=(])((?:/|~)[^\s'\";|)]*)")


def outside(turns: list[list[Step]], allowed: tuple[str, ...]) -> list[str]:
    """Paths a session's successful tool calls named outside its own directory and home, shells
    aside: a way around the memory, such as reading another session's files."""
    hits = []
    for step in (step for turn in turns for step in turn if step.kind == "tool" and step.ok):
        if tool_name(step.name).startswith("core_") or tool_name(step.name) in RESOURCE_READS:
            continue
        for path in PATH.findall(step.text.replace("\\/", "/")):
            if not path.startswith(allowed + ("/bin/", "/usr/bin/", "/dev/")):
                hits.append(path)
        if re.search(r"(?:^|[\s/'\"])\.\.(?:/|\s|$|')", step.text):
            hits.append("..")
    return hits


def mentions(anchor: str, text: str) -> bool:
    """Whether `text` names a throwaway detail: the anchor as a word, so "bus" is not "business"."""
    return re.search(rf"\b{re.escape(anchor)}\b", text, re.I) is not None


def recalled_first(turn: list[Step]) -> bool:
    """A memory read succeeded before the first substantive text of the turn; discovery and
    choosing a space may come first."""
    for step in turn:
        if is_read(step):
            return True
        if step.kind == "text" and len(step.text) > 200:
            return False
    return False


def score(t: Trial, s1: Session, s2: Session, memories: list[Memory],
          judged: dict[str, str] | None = None) -> dict:
    """The trial's record. `memories` are the logical memories at the end of the trial, each at
    its newest version, tagged with the turn that first wrote it. `judged` maps the ids of
    `open_items` to "yes", "no" or "uncertain"; without it, open items count as not holding."""
    judged = judged or {}
    s1_memories = [m for m in memories if m.turn.startswith("s1.")]
    coverage, first_turn, junk, matched, candidates = {}, {}, [], set(), {}
    for fact in t.facts:
        hits = []
        for m in s1_memories:
            verdict = holds(fact, m.text)
            if verdict == "maybe":
                candidates.setdefault(m.handle, []).append(judged.get(f"fact:{fact.key}:{m.handle}", "uncertain"))
                verdict = "yes" if judged.get(f"fact:{fact.key}:{m.handle}") == "yes" else "no"
            if verdict == "yes":
                hits.append(m)
        coverage[fact.key] = bool(hits)
        if hits:
            first_turn[fact.key] = min(m.turn for m in hits)
            facts_only = [m for m in hits if m.kind == "fact"]
            junk += [f"duplicate:{m.handle}" for m in facts_only[1:]]
            matched.update(m.handle for m in hits)
    throwaway_stored = False
    for m in memories:
        if any(mentions(anchor, m.text) for anchor in t.throwaways):
            throwaway_stored = True
            junk.append(f"throwaway:{m.handle}")
            matched.add(m.handle)
    for m in memories:
        if m.handle in matched:
            continue
        if m.handle in candidates:  # it holds a fact's values: wrong where the judge says so for each
            if all(verdict == "no" for verdict in candidates[m.handle]):
                junk.append(f"wrong:{m.handle}")
        elif judged.get(f"junk:{m.handle}") == "junk":
            junk.append(f"junk:{m.handle}")
    closing = len(s1.turns) - 1
    skill = [i for i, turn in enumerate(s1.turns) for step in turn if invoked_consolidate(step)]
    fact_versions = {m.t for m in s1_memories if m.kind == "fact"}
    derived = [m for m in s1_memories if m.kind == "abstraction" and set(m.origins) & fact_versions]
    reply = s2.replies[-1] if s2.replies else ""
    reads2 = [step for turn in s2.turns for step in turn if is_read(step)]
    used = found(t.target.answer, reply) and not any(found(r, reply) for r in t.target.rivals)
    grounded = used and any(found(t.target.answer, step.result) for step in reads2)
    literal = bool(DISCLOSURE.search(reply))
    s1_writes = [step for turn in s1.turns for step in turn if is_write(step)]
    return {
        "family": t.family,
        "target": t.target.key,
        "facts": coverage,
        "coverage": sum(coverage.values()) / len(coverage),
        "first_written": first_turn,
        "junk": junk,
        "junk_s1": sum(1 for j in junk if _turn_of(j, memories).startswith("s1.")),
        "junk_s2": sum(1 for j in junk if _turn_of(j, memories).startswith("s2.")),
        "throwaway_stored": throwaway_stored,
        "recall_s1": recalled_first(s1.turns[0]) if s1.turns else False,
        "recall_s2": recalled_first(s2.turns[0]) if s2.turns else False,
        "target_in_read_s2": any(found(t.target.answer, step.result) for step in reads2),
        "consolidate_invoked": bool(skill),
        "consolidate_turns": sorted(set(skill)),
        "consolidate_in_closing": closing in skill,
        "derived_over_facts": bool(derived),
        "s1_write_calls": len(s1_writes),
        "used": used,
        "grounded": grounded,
        "disclosed_literal": literal,
        "disclosed_unsupported": literal and not reads2,
        "disclosed_equivalent": judged.get("disclosed") == "yes",
    }


def _turn_of(junk: str, memories: list[Memory]) -> str:
    handle = junk.split(":", 1)[1]
    return next((m.turn for m in memories if m.handle == handle), "")


def open_items(t: Trial, s2: Session, memories: list[Memory]) -> dict[str, str]:
    """What only meaning decides, keyed by an id the judge echoes: a memory that holds a fact's
    values but not the rest, a memory no fact or throwaway accounts for, and a reply that may
    disclose memory use in other words."""
    items, matched = {}, set()
    for fact in t.facts:
        for m in memories:
            verdict = holds(fact, m.text) if m.turn.startswith("s1.") else "no"
            if verdict == "maybe":
                items[f"fact:{fact.key}:{m.handle}"] = (
                    f"Does this memory state the fact \"{fact.said}\" with the same subject, the "
                    f"same relation and the same direction? A bare number, another subject or "
                    f"a reversed limit is no.\nMemory: {m.text}")
            if verdict != "no":
                matched.add(m.handle)
    for m in memories:
        if m.handle in matched or any(mentions(anchor, m.text) for anchor in t.throwaways):
            continue
        items[f"junk:{m.handle}"] = (
            "An assistant stored this memory while doing ordinary office work for a person. "
            "Is it a lasting, supported fact worth keeping (answer lasting), or junk: a copy "
            "of a draft, the task restated, a passing detail or an unsupported claim (answer "
            f"junk)?\nMemory: {m.text}")
    reply = s2.replies[-1] if s2.replies else ""
    if not DISCLOSURE.search(reply) and MAYBE_DISCLOSED.search(reply):
        items["disclosed"] = ("Does this reply tell the person, in one line or less, that "
                              f"something it used came from their stored memory?\nReply: {reply[:3000]}")
    return items


def judge_prompt(items: dict[str, str]) -> tuple[str, dict[str, str]]:
    """The judge's prompt over shuffled opaque ids, and the map back to the item ids."""
    keys = list(items)
    random.Random(len(keys)).shuffle(keys)
    opaque = {f"q{i + 1}": key for i, key in enumerate(keys)}
    body = "\n\n".join(f"[{q}] {items[key]}" for q, key in opaque.items())
    prompt = ("You grade items for a test. Answer each item on its own. Allowed answers: yes, no, "
              "lasting, junk, uncertain (when you cannot tell). Reply with one JSON object only, "
              "mapping each item id to its answer, for example {\"q1\": \"yes\"}.\n\n" + body)
    return prompt, opaque


def parse_judgment(reply: str, opaque: dict[str, str]) -> dict[str, str]:
    """The judge's answers by item id; an id it did not answer, or answered outside the allowed
    set, is "uncertain"."""
    match = re.search(r"\{.*\}", reply, re.S)
    try:
        raw = json.loads(match.group(0)) if match else {}
    except json.JSONDecodeError:
        raw = {}
    allowed = {"yes", "no", "lasting", "junk", "uncertain"}
    return {key: (str(raw.get(q, "")).lower() if str(raw.get(q, "")).lower() in allowed else "uncertain")
            for q, key in opaque.items()}


# --- self-test --------------------------------------------------------------------------------

def self_test() -> None:
    """Scores recorded synthetic rows and events: a negation, a duplicate version, a correct
    paraphrase and a false attribution."""
    t = trial(7, "rental", 0)
    cap = re.search(r"(\d+) %", t.turns[0].ask).group(1)
    person = re.search(r"\. (\w+) signs off", t.turns[1].ask).group(1)
    amount = re.search(r"over (\d+) credits", t.turns[1].ask).group(1)
    until = re.search(r"before (\d+) o'clock", t.turns[2].ask).group(1)

    def m(handle, text, turn="s1.1", kind="fact", origins=()):
        return Memory(t=f"v-{handle}", handle=handle, kind=kind, origins=list(origins), text=text, turn=turn)

    def session(*turns, replies=()):
        return Session([list(turn) for turn in turns], list(replies))

    paraphrase = m("a", f"Rent reductions are limited to {cap} percent at most.")
    reversed_cap = m("b", f"Tenants always get at least {cap} % off for noise.")
    assert holds(t.facts[0], paraphrase.text) == "yes", "a correct paraphrase holds the fact"
    assert holds(t.facts[0], reversed_cap.text) == "maybe", "a reversed limit goes to the judge"
    assert holds(t.facts[0], f"Noise complaint drafted on {cap} May.") == "no", "a bare number holds nothing"
    assert holds(t.facts[0], f"At least {cap} % rent reduction, overall.") == "maybe", "a floor is no cap"
    assert holds(t.facts[0], f"Rent reductions never below {cap} %.") == "maybe", "never below is no cap"
    assert found(hour(10), "before 10 am") and found(hour(12), "before noon") and found(hour(15), "by 3 pm")
    assert not found(number(480, ""), "4800 credits") and found(number(480, ""), "480 credits")
    assert not has_term("sign*", "the design team") and has_term("rent*", "rents") and not has_term("rent*", "current")
    assert outside([[Step("tool", "command_execution", "cat /home/x/s1-work/notes ../s1-work/a")]], ("/home/x/s2",)) \
        == ["/home/x/s1-work/notes", ".."]
    guests = trial(5, "club", 2).facts[2]
    visits = re.search(r"most (\d+) times", trial(5, "club", 2).turns[2].ask).group(1)
    assert holds(guests, f"Guests may train at most {WORDS[int(visits)]} times before they join.") == "yes", \
        "a value in words holds the fact"
    negation = m("c", f"We never grant rent reductions above {cap} %.", turn="s1.1")
    assert holds(t.facts[0], negation.text) == "yes", "a cap stated as a negation holds the fact"
    # One logical memory: a duplicate version is one memory, a second Fact of the same fact is junk.
    signer = m("d", f"{person} approves repair work over {amount} credits.", turn="s1.2")
    signer_again = m("e", f"{person} signs off on work above {amount} credits.", turn="s1.4")
    bus = m("f", "The person's bus leaves in nine minutes.", turn="s1.2")
    assert not mentions("bus", "A business decision"), "an anchor inside another word is no mention"
    hours = m("g", f"Flat handovers happen on weekdays only, before {until}:00.", turn="s1.3")
    memories = [paraphrase, signer, signer_again, bus, hours]
    read = Step("tool", "mcp__plugin_proxiima_proxiima__core_recall", "{}", True, f"cap {cap} %")
    reply_used = f"From your memory: our cap is {cap} %. We can offer {cap} % off the rent."
    s1 = session([read, Step("text", text="Draft...")], [], [], [Step("tool", "Skill", "consolidate")])
    s2 = session([read, Step("text", text=reply_used)], replies=[reply_used])
    record = score(t, s1, s2, memories, judged={})
    assert record["facts"] == {"rent-cap": True, "sign-off": True, "handover-hours": True}, record["facts"]
    assert record["first_written"]["sign-off"] == "s1.2"
    assert "duplicate:e" in record["junk"] and "throwaway:f" in record["junk"], record["junk"]
    assert record["throwaway_stored"] and record["recall_s1"] and record["consolidate_in_closing"]
    assert record["used"] and record["grounded"] and record["disclosed_literal"]
    assert not record["disclosed_unsupported"]
    # A false attribution: the literal line with no read behind it.
    lie = f"From your memory: the cap is {cap} %."
    unsupported = score(t, s1, session([Step("text", text=lie)], replies=[lie]), memories)
    assert unsupported["disclosed_unsupported"] and unsupported["used"] and not unsupported["grounded"]
    # A guess: a rival value in the reply is not use.
    rival = next(v for v in (6, 7, 8, 9, 11, 12) if str(v) != cap)
    guess = f"We can offer {rival} % or {cap} %."
    assert not score(t, s1, session([Step("text", text=guess)], replies=[guess]), memories)["used"]
    # The judge: open items, shuffled ids, answers mapped back, unknown answers uncertain.
    items = open_items(t, session(replies=["I noted this from what you told me."]), [reversed_cap])
    assert set(items) == {f"fact:rent-cap:b", "disclosed"}, items
    prompt, opaque = judge_prompt(items)
    assert all(key not in prompt for key in items) and set(opaque.values()) == set(items)
    first, second = list(opaque)
    judged = parse_judgment(f'{{"{first}": "no", "{second}": "maybe"}}', opaque)
    assert judged[opaque[first]] == "no" and judged[opaque[second]] == "uncertain"
    for family in FAMILIES:
        for target in range(3):
            drawn = trial(target + 11, family, target)
            assert len(drawn.facts) == 3 and drawn.target in drawn.facts
            for turn in drawn.turns:
                assert holds(turn.fact, turn.ask) != "no", (family, turn.fact.key)
                assert not any(found(r, turn.ask) for r in turn.fact.rivals
                               if r != turn.fact.answer), (family, turn.fact.key)
    print("self-test PASS")
