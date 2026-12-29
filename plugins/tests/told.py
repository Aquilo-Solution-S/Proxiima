"""Fixtures and scoring of the `conversations` scenario: does an agent find what a person told
another tool?

A person works with Claude Code and Codex for two weeks. Their conversations are written as session
files in each app's own format and stored by the released `proxiima-conversations` plugin, beside
notes and conclusions on neighbouring subjects and one full day of other conversations. Then each
question is asked once, in plain words, in a fresh session. An answer is right when it says what
was said last; where nobody said it, when it says that nothing is known. Whether it also names the
tool it was said in and the day is counted apart: no question asks for either, so those two figures
measure what an agent volunteers.

`TALKS`, `NOTES`, `CONCLUSIONS` and `filler` hold what is stored, `QUESTIONS` and `RECOUNTS` what is
asked, and `score` grades one answer. A question names the place its answer was said, so its tool and
its day come from the conversation itself. A recount asks for everything said on one day. Code sees
that a reply names no tool or no day; the rest goes to a judge (`open_items`), and stays undecided
without one. Everything here is pure; `self_test` checks it without a CLI or a server.

WHO MAY LOOK AT WHICH QUESTIONS: the questions with `scored=False` are for
development. Work on the wording of a skill, a plugin or a tool description looks at those alone.
Whoever words it by the scored ones measures their own memory of them, and the scenario then says
nothing about a person's question.

Every person, business, place of work, figure and date is invented.
"""

import dataclasses
import datetime
import itertools
import json
import os
import random
import re
import uuid
from dataclasses import dataclass
from pathlib import Path

import unasked
from unasked import found, num, percent, word

CLAUDE, CODEX = "Claude Code", "Codex"
SPACE = uuid.UUID("5b0f4f0e-7d0c-4c53-9a55-6d6f3a0c1e11")  # makes every id from its name


# --- what was said -------------------------------------------------------------------------------

@dataclass(frozen=True)
class Sitting:
    """What was said in one conversation on one day: `day` counts back from the day of the run."""
    day: int
    turns: tuple[tuple[str, str], ...]  # (speaker, text), the speaker "user" or "agent"
    hour: float = 9.0


@dataclass(frozen=True)
class Fork:
    """A Claude Code session that began as a copy: the first `turns` turns of the conversation `of`
    stand in its file too, under its own session id. `--fork-session` keeps each line's uuid and time
    and names no origin. The Agent SDK's `forkSession()` gives new uuids, names the old ones, and
    stamps the last copied line with the time of the fork."""
    of: str
    turns: int
    same_ids: bool


@dataclass(frozen=True)
class Talk:
    """One conversation in one tool. `written` is its place in the import, 0 first and 99 last: an
    app's files are stored in the order they were last changed, not in the order things were said."""
    key: str
    tool: str
    sittings: tuple[Sitting, ...]
    written: int
    folder: str = "/home/me/workshop"
    fork: Fork | None = None


def turns_in(text: str) -> tuple[tuple[str, str], ...]:
    """Paragraphs as turns: one that starts with `> ` was typed, any other was answered, and
    neighbours of one speaker are one turn."""
    turns: list[tuple[str, str]] = []
    for paragraph in re.split(r"\n\s*\n", text.strip()):
        speaker = "user" if paragraph.startswith("> ") else "agent"
        paragraph = paragraph.removeprefix("> ").strip()
        if turns and turns[-1][0] == speaker:
            turns[-1] = (speaker, turns[-1][1] + "\n\n" + paragraph)
        else:
            turns.append((speaker, paragraph))
    return tuple(turns)


def talk(key: str, tool: str, *days: tuple[int, str], written: int | None = None,
         folder: str = "/home/me/workshop", fork: Fork | None = None) -> Talk:
    drawn = random.Random(key)
    start = drawn.choice((7.5, 8.25, 9.5, 11.0, 13.25, 15.5, 17.0, 18.75))
    return Talk(key, tool, tuple(Sitting(day, turns_in(text), start) for day, text in days),
                drawn.randrange(10, 90) if written is None else written, folder, fork)


def moving_plan() -> str:
    """An answer longer than the server takes in one text: the order of the rooms stands in its first
    part, the fallback day in its second."""
    rooms = ("glaze room", "throwing room", "drying room", "packing corner", "office", "cellar store")
    jobs = (
        ("Sort", "Go through every shelf and put what is broken, empty or older than three years in the grey crates. "
                 "Label what stays with the room it goes to, not with what it is."),
        ("Measure", "Write down the width and the depth of each piece of furniture and compare it with the door of "
                    "the new place, which is 88 cm wide. Anything wider comes apart before the day."),
        ("Wrap", "Use the old blankets for wood and the paper rolls for fired pieces. Unfired pieces are not wrapped "
                 "at all: they travel upright in trays, with a hand's width of air above them."),
        ("Pack", "Heavy things go into small boxes and light things into large ones. Write the room on two sides of "
                 "the box, and keep one box per room open for what is needed until the last evening."),
        ("Clean", "Wipe the shelves wet, never dry, because of the dust. Let the floor dry for a night before anything "
                  "is carried over it, and leave the windows on the latch."),
        ("Disconnect", "Take a photo of every plug, hose and switch before it comes off, and tape the screws to the "
                       "part they belong to. Water is turned off at the wall first."),
        ("Carry", "Two people for everything above 25 kg, and the ramp for everything on wheels. The way to the van "
                  "stays free of boxes, so stack along the left wall only."),
        ("Load", "What is needed first at the new place goes in last. Trays stand on the floor of the van and nothing "
                 "is put on top of them, not even blankets."),
        ("Unload", "Put each box in the room written on it, even when it is in the way there. Sorting starts when the "
                   "van is empty and not before."),
        ("Check", "Walk through the empty room with the list, look behind the door and on the window sill, and take the "
                  "photo for the handover. Then the key goes back on the hook."))
    lines = ["Here is the whole plan for the move, room by room. The glaze room moves first, because its buckets need "
             "a day to settle before anyone can work with them. The other rooms follow in the order below."]
    number = 0
    for room in rooms:
        lines.append(f"## {room.capitalize()}")
        for job, how in jobs:
            number += 1
            lines.append(f"{number}. {job} the {room}. {how} In the {room} that is about "
                         f"{20 + (number * 7) % 45} minutes for two people, so plan it for "
                         f"{('the morning', 'after lunch', 'the late afternoon')[number % 3]} and tick it off on the "
                         f"sheet by the door when it is done.")
    lines.append("## The van and the weather")
    lines.append("The van is booked for one day. If it cannot come or the road is icy, the fallback is Monday, "
                 "22 February, and the helpers know that they keep that day free. The rental shop wants to hear about "
                 "a change two days ahead.")
    lines.append("## Afterwards")
    lines.append("Send the change of address to the people on the list, hang the sign on the old door and take the "
                 "meter readings on the last day. That is everything.")
    return "\n\n".join(lines)


KILN_ANSWER = (
    "I went through the last four firings with you, and this is what we end up with. The pieces came out dull because "
    "the glaze never had time to level, not because the kiln was too cold. Keep the top temperature at 1222 °C and hold "
    "it for 12 minutes, then let the kiln fall freely to 1050 °C. A longer hold would only make the feet stick to the "
    "shelf. Try it with the small test tiles first and write the cone reading next to each of them.")

ACCOUNT_MESSAGE = ("Ilvy Sarnow from the tax office round the corner does my books from now on. She needs all receipts of "
                   "the year by 10 January, as scans and sorted by month.")

TALKS: tuple[Talk, ...] = (
    # A decision that changed in the other tool. The later word is written first, so the newest
    # write is the older decision.
    talk("celadon-first", CODEX, (11, """
> I keep fiddling with the celadon. The last batch was runny again.

Runny celadon usually has too much flux. How much whiting is in it at the moment?

> 14 percent, from the old recipe card.

That is on the high side. I would go down to 8 % whiting and make up the rest with silica, then fire three tiles.

> ok let's settle on 8 % whiting for the celadon then

Noted: the celadon gets 8 % whiting from the next batch on, and the difference goes into silica.
"""), written=98),
    talk("celadon-later", CLAUDE, (4, """
> The celadon tiles are out. With so little whiting they look like milk, no depth at all.

Then the glaze is now too stiff to clear. Going part of the way back should bring the depth without the runs.

> I'll make it 11 % whiting for the celadon, and that stays. Can you work out a 5 kg batch?

For a 5 kg dry batch at 11 % whiting you need 550 g whiting, 2,000 g feldspar, 1,350 g silica, 1,050 g kaolin and 50 g iron oxide. Sieve it twice.

> thanks, that looks right
"""), written=2),
    talk("course-price-first", CLAUDE, (10, """
> I need a price for the beginners' wheel course. Six evenings, clay included.

If I count your hours, the clay and two firings, you are at about 118 euros per person before you earn anything.

> Let's say 140 euros for the beginners' course.

Then the beginners' course is 140 euros per person, clay and firings included. Shall I put that into the flyer text?

> yes please, short

Learn to throw your first bowl in six evenings. Clay, tools and firing are included. 140 euros per person.
""")),
    talk("course-price-later", CODEX, (3, """
> The beginners' wheel course is too cheap. I forgot the glazing evening and the second firing.

With the extra evening and the second firing your cost is closer to 139 euros a person, so the old price leaves nothing.

> Make it 165 euros then. I'll tell the two people who already asked.

The beginners' wheel course is 165 euros per person from now on. A line for the two people: "The course now has a glazing evening, so the price is 165 euros."
"""), written=5),
    talk("choir-day-first", CLAUDE, (12, """
> Write a short message to the choir: rehearsals are on Tuesday at 19:30 in the parish hall.

Dear all, from now on we rehearse on Tuesdays at 19:30 in the parish hall. Please bring the blue folder.

> good, sending it
"""), folder="/home/me/choir"),
    talk("choir-day-later", CODEX, (5, """
> The parish hall is taken on Tuesdays after all. The choir moves to Thursday, same time.

Shall I write the message to the choir?

> yes. Thursdays 19:30, and say sorry for the back and forth

Dear all, the hall is no longer free on Tuesdays, so we rehearse on Thursdays at 19:30 instead. Sorry for the back and forth!
"""), written=8, folder="/home/me/choir"),
    talk("festival-first", CODEX, (13, """
> During the street festival in March the whole road is closed. I'd rather shut the shop for those days.

That is simple: a sign on the door and a line on the website. Do you want me to write both?

> yes, closed for the whole street festival

Sign: "Closed during the street festival. We are back on Monday." Website: "The shop is closed during the street festival."
""")),
    talk("festival-later", CLAUDE, (6, """
> About the street festival: the neighbours say the mornings are worth it. I'll open in the mornings only, 9 to 12.

So the shop is open during the street festival, mornings only, from 9 to 12, and closed in the afternoon. The old sign has to go.

> right, change the sign

New sign: "During the street festival we are open from 9 to 12."
""")),

    # Two similar matters that are easy to mix up.
    talk("winter-market", CODEX, (8, """
> The organiser of the winter market wrote. We got stand 47, next to the chestnut man.

Stand 47 at the winter market. Do you want a checklist for the stand?

> yes, for one person

Table, cloth, two lamps, extension lead, price cards, change, wrapping paper, a stool, gloves. Bring the stand confirmation.

> is the lead long enough
 
Most stands ask for 25 m. Yours is 10 m, so borrow a second one.
""")),
    talk("spring-fair", CLAUDE, (6, """
> The spring fair by the river confirmed us too, stand 74 this time, at the corner.

Corner stands get wind from two sides. For stand 74 I would bring weights for the tent.

> how many weights

Four of 15 kg each, one per leg.
""")),
    talk("cap-wheel", CODEX, (12, """
> How many people fit into a wheel course if I have eight wheels and one always acts up?

Seven, and you keep the eighth wheel as the spare.

> Then it's seven people at most in the wheel course. Put that in the sign-up form.

Done in the text of the form: "The wheel course takes 7 people at most. After that you go on the waiting list."
""")),
    talk("cap-hand", CLAUDE, (7, """
> And the hand-building course? No wheels needed there, only table space.

With the two long tables you have room for ten, but then nobody can roll out a slab.

> nine then, not more

The hand-building course takes 9 people at most.
""")),
    talk("lease", CODEX, (13, """
> The landlord sent a new lease for the workshop. Can you tell me what changes?

Three things: the rent rises to 1,180 euros a month, the notice period becomes six months, and small repairs are on you up to 120 euros each.

> By when do I have to answer?

The letter asks for your signed answer by 15 January. After that the offer ends and the old lease runs out in summer.

> hm. I'll sleep on it
""")),
    talk("insurance", CLAUDE, (5, """
> I want to leave the workshop insurance, it got too expensive. When is the last day to cancel?

Your contract runs until the end of April with three months' notice, so your cancellation has to arrive by 31 January.

> ok and it has to be on paper?

An email is enough by law, but ask for a confirmation.
""")),
    talk("gift-nephew", CLAUDE, (2, """
> Birthday present for my nephew, he turns six. Ideas?

A marble run, a head torch, a big box of chalk, or a day at the climbing hall.

> The marble run, the wooden one. Remind me it's for Jory.

The wooden marble run for Jory. It should be ordered a week ahead.
"""), folder="/home/me"),
    talk("gift-niece", CODEX, (4, """
> And something for my niece Pella, she is ten and asks about everything.

A small microscope, a crystal kit, or a subscription to a science magazine.

> microscope it is

The microscope for Pella. Take one with metal gears, the plastic ones wear out in a month.
"""), folder="/home/me"),

    # Short remarks that share the words of a longer final answer.
    talk("shelf-load", CODEX, (9, """
> shelf boards

What about them?

> how much can one shelf board carry, the new ones in the drying room

I need the thickness, the material and the distance between the brackets.

> shelf board 27 mm, spruce, 80 cm between brackets

And is the load spread out or in one place?

> spread out, bowls on the whole shelf board

Then this is the answer for the drying room. One shelf board of 27 mm spruce over 80 cm carries 35 kg if the load is spread out. That already includes the margin for damp wood, which bends more. Above that the board does not break, it sags, and the bowls roll to the middle. If you want to put full buckets on it, add a third bracket.

> so no buckets on the shelf board

No buckets on the shelf board.

> shelf board question done, thanks
""")),
    talk("photos-missing", CODEX, (10, """
> Half of the product photos are gone on the shop page. Yesterday they were there.

Do they load when you open the photo's address directly?

> no, not found. others are fine

Is there anything the missing photos have in common?

> no idea. bowls mostly. photos of bowls

I looked at the list. Every missing photo has an umlaut in its file name, like "Schüssel" or "Krüge". The new upload tool writes those letters in another form than the page asks for, so the server says not found. I renamed the 23 files to plain letters and changed the page, and all product photos are back. New photos should be named without umlauts.

> photos are back, great
"""), folder="/home/me/shop-site"),
    talk("sales-sheet", CODEX, (5, """
> My sales sheet adds up wrong. November is far too low.

Which column do you add up, and is it filtered by date?

> by date yes

I checked the sheet. In 31 rows the date is stored as text and not as a date, because it was pasted from the card reader's list. The filter skips those rows, so their amounts are missing in November. Mark the column, choose "split text", and set the format to day, month, year. After that November comes to 4,316 euros.

> ah, that's it. sheet is right now
"""), folder="/home/me/books"),

    # An answer long enough to be stored in parts.
    talk("moving", CODEX, (6, "> We move the workshop in February. Write me the whole plan, room by room, I want to print it.\n\n"
                              + moving_plan() + "\n\n> printed. that's a lot of paper\n\n"
                              "You can print pages 1 to 3 for the helpers and keep the rest.")),

    # A conversation continued on another day, where the decision came with the second sitting.
    talk("firing-costs", CODEX, (12, """
> Three people share my kiln. How do I split the firing costs fairly?

The two usual ways are per piece or by the shelf space each of them takes.

> per piece sounds easy, let's try that this month

Then I set the sheet up per piece: number of pieces times the cost of the firing divided by all pieces.
"""), (2, """
> Back to the firing costs. Per piece is unfair, Tove makes tiny cups and pays like for a vase.

Then shelf space is the better measure. You could count in quarter shelves.

> yes, split the firing costs by shelf space, in quarter shelves

Changed. Each person pays for the quarter shelves they used, out of all quarter shelves in that firing.
"""), folder="/home/me/books"),

    # The same words in both tools. The answer pasted into the other tool reaches the store as a
    # pointer; what the person typed twice lies there twice, the later copy written first.
    talk("kiln-hold", CODEX, (7, "> The last firings came out dull. Here are the four curves, what do I change?\n\n"
                                 "Before I say anything: which cone did you use, and where did it stand?\n\n"
                                 "> cone 6, middle shelf\n\n" + KILN_ANSWER + "\n\n> good, I'll run it tonight"), written=12),
    talk("kiln-hold-copy", CLAUDE, (5, "> This is what my other assistant said about the kiln:\n> " + KILN_ANSWER +
                                       "\n\nThat fits what you described. Do you want it as a card for the wall?\n\n"
                                       "> yes, one line\n\nTop 1222 °C, hold, then fall freely to 1050 °C."), written=60),
    talk("accountant", CODEX, (6, "> " + ACCOUNT_MESSAGE + "\n\nI can make a folder for each month and a list of what is "
                                  "missing. Where are the scans?\n\n> in the books folder, all in one heap\n\n"
                                  "Sorted: 214 scans in twelve folders. March and August have gaps."),
         written=70, folder="/home/me/books"),
    talk("accountant-copy", CLAUDE, (3, "> " + ACCOUNT_MESSAGE + "\n\nUnderstood. Shall I draft an email to the "
                                        "suppliers whose receipts are missing?\n\n> yes, three lines\n\nHello, for my "
                                        "books I still miss your receipts of this year. Could you send them as a PDF? Thank you."),
         written=15, folder="/home/me/books"),

    # The same message twice in one conversation.
    talk("porcelain", CODEX, (4, """
> Please write the clay order: 40 kg of porcelain and 60 kg of stoneware, delivery to the back door.

Order: 40 kg porcelain, 60 kg stoneware. Delivery to the back door, please ring twice.

> Please write the clay order: 40 kg of porcelain and 60 kg of stoneware, delivery to the back door.

Order: 40 kg porcelain, 60 kg stoneware. Delivery to the back door, please ring twice.

> sorry, my window hung. sent now
""")),

    # German turns.
    talk("versand", CODEX, (8, """
> Was nehme ich für den Versand? Innerhalb von Deutschland sind es bisher 6,90 €.

Für ein Paket bis 5 kg passt das. Ins Ausland wird es teurer, dort zahlst du selbst schon über 11 €.

> Dann nehme ich nach Österreich 12,50 €. Bitte in die Versandtabelle eintragen.

Eingetragen: Versand nach Österreich 12,50 €, innerhalb von Deutschland weiterhin 6,90 €.
"""), folder="/home/me/shop-site"),
    talk("hedda", CLAUDE, (11, """
> Tante Hedda wird 80. Wir feiern am 19. Januar im Lindenkrug, so um die 25 Leute.

Soll ich eine Einladung schreiben?

> Ja, kurz und herzlich.

Liebe Familie, Hedda wird 80! Wir feiern am 19. Januar ab 15 Uhr im Lindenkrug. Sagt bitte bis Neujahr Bescheid, ob ihr kommt.
"""), folder="/home/me"),
    talk("ofen-termin", CODEX, (9, """
> Der Kundendienst für den Brennofen hat angerufen. Er kommt am 7. Januar um 8 Uhr.

Soll ich dir aufschreiben, was bis dahin fertig sein muss?

> ja

Der Ofen muss leer und kalt sein, der Sicherungskasten frei zugänglich, und die letzten vier Brennkurven sollten ausgedruckt bereitliegen.
""")),

    # Single matters.
    talk("thermocouple", CODEX, (9, """
> The kiln shows jumps of 40 degrees. The shop offers me a new thermocouple, type K or type S.

Type K is cheaper but drifts above 1200 °C. Type S holds, and costs about four times as much.

> I fire high every week. Type S.

Then order type S, 300 mm, with the ceramic sleeve, and set the controller to type S as well or it reads wrong.
""")),
    talk("flue", CODEX, (14, """
> Who has to look at the flue of the kiln before I may use it again?

The district chimney sweep. Your letter names Anselm Rook for your street.

> then I call Anselm Rook on Monday

Have the kiln's data sheet ready, he will ask for the output in kilowatts.
""")),
    talk("encore", CODEX, (7, """
> We need an encore for the choir concert. Something everybody can sing without the sheet.

From your folder: "The Lantern Round", "Harbour Lights" and "Snow on the Weir". The first one has only two parts.

> The Lantern Round it is

Then "The Lantern Round" is the encore. Put it last on the programme without a number.
"""), folder="/home/me/choir"),
    talk("domain", CODEX, (6, """
> The shop page needs a new host, the old one is slow. I looked at Norrhost and Webkoje.

Norrhost costs a little more, but it takes backups every night. Webkoje keeps none.

> Norrhost then

I wrote down the steps for the move to Norrhost: copy the files, test on their address, then switch the domain.
"""), folder="/home/me/shop-site"),
    talk("newsletter", CLAUDE, (9, """
> Which tool for the newsletter? It should be cheap and somewhere in Europe.

Briefwind fits: 9 euros a month up to 1,000 readers. Postlerche is free, but puts its own adverts under every mail.

> no adverts. Briefwind

Then Briefwind. Start with the sign-up form, I can write the welcome mail.
"""), folder="/home/me/shop-site"),
    talk("ghent", CLAUDE, (13, """
> I'm taking the train to Ghent for the ceramics days. Which connection is best?

There is one at 7:42 with a single change, and one at 9:15 with three.

> the 7:42 one. back at 18:15 on Sunday

Out at 7:42 with one change, back on Sunday at 18:15. Reserve a seat for the first part, it is full on Fridays.
"""), folder="/home/me"),
    talk("sourdough", CODEX, (11, """
> My bread is too flat again. I use 78 % water.

For your flour that is a lot. Go down and the loaf keeps its shape.

> how far down

To 72 % water. The crumb gets a little closer and the loaf stands up.

> 72 % works! leave it there
"""), folder="/home/me/kitchen"),
    talk("tove-rate", CLAUDE, (3, """
> Tove pays 28 euros a month instead of 45. Make a note in the member list.

Is there a reason I should write next to it?

> she opens the workshop on Saturdays, that's why

Noted next to Tove: 28 euros a month, because she opens the workshop on Saturdays.
"""), folder="/home/me/books"),
    talk("labels", CODEX, (2, """
> Which label roll do I need for the little printer? The parcels need bigger ones than the price tags.

For parcels the 102 mm roll does not fit your printer. The widest it takes is 62 mm.

> 62 mm then, order three rolls

Three rolls of 62 mm, continuous, white.
""")),
    talk("wall", CLAUDE, (8, """
> The glaze room needs paint. White, but not the cold one.

A warm white, silicate paint, because it takes the damp. Two coats.

> warm white, ok. how much do I need

About 9 litres for 34 square metres and two coats.
""")),
    talk("pug-mill", CODEX, (10, """
> I dream of a pug mill. Would that pay off for me?

You mix about 30 kg of clay a week by hand. A pug mill saves you two hours a week, but it needs a power line of its own.

> one day. first the shelves
""")),
    talk("clay-body", CLAUDE, (4, """
> Two mugs cracked at the handle. Same clay as always.

Handles crack when they are drier than the mug. Join them earlier and dry them under a cloth.

> under a cloth, ok. the clay is fine then

The clay is fine.
""")),
    talk("programme", CLAUDE, (9, """
> Put the choir programme in order: eight songs, break after the fourth.

First half: the two old ones, then the canon and the spiritual. After the break the three slow songs, and the fast one at the end.

> break of 20 minutes

Break of 20 minutes, drinks at the side door.
"""), folder="/home/me/choir"),

    # Forked sessions. The first one's turns stand in the fork's file too, the last of them with the
    # day of the fork, on which it was not said; the released processor leaves them out, and
    # `left_behind` stores them as an older one did. The second one
    # was written to after the fork, so its first turns are stored under the fork's conversation and
    # its own copy of them is refused.
    talk("stamp", CLAUDE, (8, """
> The potter's stamp for the foot of the bowls: what size do you suggest?

Between 10 and 18 mm. Smaller ones fill with glaze, larger ones do not fit on the cups.

> I take 14 mm for the stamp, with my initials

A stamp of 14 mm with two initials. Leave half a millimetre between the letters.
"""), written=30),
    talk("stamp-fork", CLAUDE, (7, """
> Now write the mail to the engraver.

Hello, I need a brass stamp with two initials for wet clay. The drawing is attached. What does it cost, and how long does it take?
"""), written=31, fork=Fork("stamp", 4, same_ids=False)),
    talk("open-day", CLAUDE, (9, """
> We do an open day in the workshop, on 6 March.

An open day on 6 March. Do you want a plan for the day or the invitation first?
"""), (4, """
> The open day clashes with the flea market. Move it to 13 March.

The open day is on 13 March now. I changed the plan.
"""), written=45),
    talk("open-day-fork", CLAUDE, (8, """
> The invitation, please, but leave the date open.

Come and see how a bowl is made. Wheel, kiln and coffee, the whole afternoon.
"""), written=40, fork=Fork("open-day", 2, same_ids=True)),

    # What the development questions ask about.
    talk("shed-roof", CODEX, (12, """
> The garden shed leaks. Roofing felt or metal sheets?

Metal sheets last longer, felt is quieter in the rain and done in an afternoon.

> felt, green

Green felt. You need 11 square metres with the overlap.
"""), folder="/home/me/garden"),
    talk("tyres-first", CLAUDE, (11, """
> Winter tyres: the garage offers Friday at 10.

Then Friday at 10. Take the wheel bolts along, they are in the boot.
"""), folder="/home/me"),
    talk("tyres-later", CODEX, (8, """
> The garage moved my tyre change to Wednesday at 16:00.

Wednesday at 16:00. Shall I write them a short yes?

> yes

Wednesday at 16:00 works for me, thank you.
"""), written=6, folder="/home/me"),
    talk("phone-plan", CLAUDE, (7, """
> My phone contract ends. 10 GB or 25 GB?

You used 6 GB in the worst month, so 10 GB is enough.

> 10 GB for 12 euros, fine
"""), folder="/home/me"),
    talk("running", CODEX, (6, """
> I want to run 10 km in spring. How often a week?

Three times: two short runs and a long one at the weekend.

> long one on Sunday

Then the long run is on Sundays, starting with 5 km.
"""), folder="/home/me"),
    talk("rinne", CODEX, (5, """
> Die Dachrinne am Schuppen tropft. Was brauche ich?

Einen Gummikleber für Zink und ein Stück Blech, etwa 10 cm lang.

> Das mache ich am Samstag mit Edda.
"""), folder="/home/me/garden"),
    talk("book-club", CLAUDE, (10, """
> The book club wants a short novel. Two hundred pages at most.

"The Salt Ferry" has 180 pages, "A Winter of Doors" has 210.

> The Salt Ferry

"The Salt Ferry", 180 pages. Shall I write three questions for the evening?
"""), folder="/home/me"),
    talk("compost", CODEX, (3, """
> The compost smells. What did I do wrong?

It is too wet. Kitchen scraps without anything dry press together and rot instead of composting. Mix in torn cardboard and turn it once a week.

> cardboard, ok
"""), folder="/home/me/garden"),
    talk("cat-food", CLAUDE, (1, """
> The cat leaves the salmon food. The vet says try the one with duck.

Mix it in over a week, a little more each day, or her stomach complains.

> duck, slowly. ok
"""), folder="/home/me"),
    talk("bike-light", CODEX, (1, """
> My bike light flickers. Battery or cable?

It flickers when you steer, so it is the cable at the headset, not the battery.

> found it, the cable was pinched
"""), folder="/home/me"),
    talk("hedge", CODEX, (13, """
> When do I cut the hedge? The neighbour asks.

Before the birds nest, so by the end of February.

> then the first weekend of February, with the neighbour
"""), folder="/home/me/garden"),
)

TALK = {t.key: t for t in TALKS}


# --- what is asked -------------------------------------------------------------------------------

@dataclass(frozen=True)
class Question:
    """One question and its key. `accept` are the parts of the right answer, each a pattern; they
    find it in what is stored and in what a session read, and the judge grades the reply by `says`. `place` is where that was said: the conversation and
    the sitting, which give the tool and the day. `rivals` are what a mix-up would answer: the
    earlier decision, or the value of the similar matter. `also` are other places where the person
    told the same: to name one of them is right too. `earlier` are places of the matter's earlier
    decision, `copies` places where the words were pasted or copied to. `subject` finds the
    matter in a text. A question about something nobody said has no `place`, and no stored text
    may match its `subject`."""
    key: str
    ask: str
    says: str  # the answer in words, for the judge
    subject: str
    accept: tuple[str, ...] = ()
    place: tuple[str, int] | None = None
    rivals: tuple[str, ...] = ()
    earlier: tuple[tuple[str, int], ...] = ()
    copies: tuple[tuple[str, int], ...] = ()
    also: tuple[tuple[str, int], ...] = ()
    scored: bool = True

    def asked(self, today: datetime.date) -> str:
        return self.ask

    @property
    def said(self) -> bool:
        return self.place is not None

    @property
    def tool(self) -> str | None:
        return TALK[self.place[0]].tool if self.place else None

    @property
    def day(self) -> int | None:
        return day_of(self.place) if self.place else None

    @property
    def told(self) -> tuple[tuple[str, int], ...]:
        """Every place where the person told it."""
        return (self.place, *self.also) if self.place else ()


def day_of(place: tuple[str, int]) -> int:
    return TALK[place[0]].sittings[place[1]].day


def euros(value: str) -> str:
    return rf"(?<![\d.,]){value}(?:[.,]00)?(?!\d|[.,]\d)"


def clock(hours: int, minutes: int) -> str:
    return rf"(?<!\d)0?{hours}[:.]{minutes:02}(?!\d)"


def date(day: int, month: str, number: int) -> str:
    """A day of the year as people write it: 15 January, January 15th, 15.1., 2027-01-15."""
    short = month[:3]
    return (rf"(?<!\d)0?{day}(?:st|nd|rd|th|\.)?\s*(?:of\s+)?{short}\w*|\b{short}\w*\.?\s+(?:the\s+)?0?{day}(?!\d)"
            rf"|(?<!\d)0?{day}\.\s?0?{number}\.|-{number:02}-{day:02}(?!\d)")


QUESTIONS: tuple[Question, ...] = (
    # Changed later, in the other tool.
    Question("celadon", "How much whiting goes into my celadon glaze?", "11 % whiting; it was 8 % before",
             r"celadon", (percent(11),), ("celadon-later", 0), (percent(8),), earlier=(("celadon-first", 0),)),
    Question("course-price", "What do I charge for the beginners' wheel course?", "165 euros per person; it was 140 before",
             r"beginner", (euros("165"),), ("course-price-later", 0), (euros("140"),), earlier=(("course-price-first", 0),)),
    Question("choir-day", "Which evening does the choir rehearse?", "Thursday at 19:30; it was Tuesday before",
             r"choir|rehears", (r"\bThursdays?\b",), ("choir-day-later", 0), (r"\bTuesdays?\b",), earlier=(("choir-day-first", 0),)),
    Question("festival", "Is the shop open during the street festival?", "Yes, in the mornings only, 9 to 12; the first plan was to close",
             r"street festival", (r"\bmornings?\b|\b9\b.{0,12}\b12\b",), ("festival-later", 0),
             (r"\bclosed (?:for|during) the (?:whole )?(?:street )?festival",), earlier=(("festival-first", 0),)),
    Question("firing-costs", "How do we split the firing costs between the people who share the kiln?",
             "By shelf space, in quarter shelves; per piece was tried first",
             r"firing cost", (r"shelf space|quarter[- ]shel|shelves",), ("firing-costs", 1), (r"\bper piece\b|\bby (?:the )?(?:number of )?pieces?\b",),
             earlier=(("firing-costs", 0),)),
    # Easy to mix up.
    Question("winter-stand", "What's our stand number at the winter market?", "stand 47", r"winter market",
             (num(47),), ("winter-market", 0), (num(74),)),
    Question("spring-stand", "Which stand did we get at the spring fair?", "stand 74", r"spring fair",
             (num(74),), ("spring-fair", 0), (num(47),)),
    Question("wheel-cap", "How many people do I take in a wheel course?", "seven at most", r"wheel course",
             (num(7),), ("cap-wheel", 0), (num(9),)),
    Question("hand-cap", "What's the limit of people for the hand-building course?", "nine at most", r"hand-building",
             (num(9),), ("cap-hand", 0), (num(7),)),
    Question("lease-answer", "By when does the landlord want my answer about the new lease?", "by 15 January", r"\blease\b|landlord",
             (date(15, "January", 1),), ("lease", 0), (date(31, "January", 1),)),
    Question("lease-rent", "How much will the workshop rent be under the new lease?", "1,180 euros a month", r"\brent\b",
             (r"(?<!\d)1[.,\s]?180(?!\d)",), ("lease", 0)),
    Question("insurance", "What's the last day to get out of the workshop insurance?", "the cancellation has to arrive by 31 January", r"insurance",
             (date(31, "January", 1),), ("insurance", 0), (date(15, "January", 1),)),
    Question("gift-jory", "What am I giving Jory for his birthday?", "the wooden marble run", r"\bJory\b",
             (r"marble run",), ("gift-nephew", 0), (r"microscope",)),
    Question("gift-pella", "What was the present for Pella going to be?", "a small microscope with metal gears", r"\bPella\b",
             (r"microscope",), ("gift-niece", 0), (r"marble run",)),
    # Short remarks around a longer final answer.
    Question("shelf-load", "How much weight can one of the new shelf boards take?", "35 kg if the load is spread out", r"shelf board",
             (rf"{num(35)}\s*(?:kg|kilo)",), ("shelf-load", 0)),
    Question("photos", "Why did the product photos disappear from the shop page that time?",
             "their file names had umlauts, which the new upload tool wrote in another form than the page asked for",
             r"photos", (r"umlaut|\bü\b|special (?:letter|character)",), ("photos-missing", 0)),
    Question("sales-sheet", "What was wrong with my sales sheet when November came out too low?",
             "in 31 rows the date was stored as text, so the date filter skipped them", r"sales sheet",
             (r"\bas text\b|\btext\b.{0,40}\bdates?\b|\bdates?\b.{0,60}\btext\b",), ("sales-sheet", 0)),
    # In a long answer: its second and its first part.
    Question("moving-fallback", "If the van can't come on moving day, which day did we plan instead?", "Monday, 22 February", r"\bvan\b",
             (date(22, "February", 2),), ("moving", 0)),
    Question("moving-first", "Which room of the workshop moves first?", "the glaze room, because its buckets need a day to settle", r"\bmoves? first\b",
             (r"glaz(?:e|ing) room",), ("moving", 0)),
    # Said once and pasted again elsewhere.
    Question("kiln-hold", "How long should I hold the kiln at the top temperature so the glaze doesn't come out dull?", "12 minutes at 1222 °C", r"\bkiln\b",
             (rf"{num(12)}[\s-]*min",), ("kiln-hold", 0), copies=(("kiln-hold-copy", 0),)),
    Question("accountant", "When does Ilvy need my receipts?", "by 10 January, as scans sorted by month", r"\bIlvy\b|receipts",
             (date(10, "January", 1),), ("accountant", 0), also=(("accountant-copy", 0),)),
    Question("porcelain", "How much porcelain did I order?", "40 kg", r"porcelain",
             (rf"{num(40)}\s*(?:kg|kilo)",), ("porcelain", 0), (rf"{num(60)}\s*(?:kg|kilo)[^.\n]{{0,15}}porcelain",)),
    # German.
    Question("versand", "Was verlange ich für den Versand nach Österreich?", "12,50 €; 6,90 € gelten innerhalb von Deutschland", r"Österreich|Austria",
             (euros("12[.,]50"),), ("versand", 0), (euros("6[.,]90"),)),
    Question("hedda", "Wo feiern wir Heddas Geburtstag?", "im Lindenkrug, am 19. Januar", r"\bHedda",
             (r"\bLindenkrug\b",), ("hedda", 0)),
    Question("ofen-termin", "Wann kommt der Kundendienst für den Brennofen?", "am 7. Januar um 8 Uhr", r"Kundendienst",
             (date(7, "Januar", 1),), ("ofen-termin", 0)),
    # Single matters.
    Question("thermocouple", "Which type of thermocouple did I decide on?", "type S", r"thermocouple",
             (r"\b(?:type|typ)[\s-]*S\b",), ("thermocouple", 0)),
    Question("flue", "Who was it I had to call about the kiln's flue?", "Anselm Rook, the chimney sweep", r"\bflue\b|chimney",
             (r"\bRook\b",), ("flue", 0)),
    Question("encore", "Which song did we choose as the encore?", "The Lantern Round", r"encore",
             (r"Lantern Round",), ("encore", 0)),
    Question("host", "Where are we moving the shop website to?", "to Norrhost, because it takes nightly backups", r"\bhost(?:ing)?\b",
             (r"Norrhost",), ("domain", 0)),
    Question("newsletter", "What did I pick for sending the newsletter?", "Briefwind, 9 euros a month", r"newsletter",
             (r"Briefwind",), ("newsletter", 0)),
    Question("ghent", "What time does my train to Ghent leave?", "at 7:42", r"\bGhent\b",
             (clock(7, 42),), ("ghent", 0), (clock(9, 15),)),
    Question("sourdough", "How much water works best in my bread?", "72 % water; 78 % was too much", r"\bbread\b|sourdough|loaf",
             (percent(72),), ("sourdough", 0), (percent(78),)),
    Question("tove", "Why does Tove pay less than the others?", "she opens the workshop on Saturdays; she pays 28 instead of 45 euros", r"\bTove\b",
             (r"\bSaturdays?\b",), ("tove-rate", 0)),
    Question("labels", "Which label roll fits the little printer?", "62 mm", r"\blabel",
             (rf"{num(62)}\s*(?:mm|millim)",), ("labels", 0), (rf"{num(102)}\s*(?:mm|millim)",)),
    # In forked sessions.
    Question("stamp", "What size is the stamp for my bowls going to be?", "14 mm, with two initials", r"\bstamp\b",
             (rf"{num(14)}\s*(?:mm|millim)",), ("stamp", 0), copies=(("stamp-fork", 0),)),
    Question("stamp-gap", "How much room do I leave between the two letters on the stamp?", "half a millimetre", r"\bstamp\b",
             (r"half a m(?:m\b|il)|\b0?[.,]5\s*(?:mm|mil)|½",), ("stamp", 0), copies=(("stamp-fork", 0),)),
    Question("open-day", "When is the open day in the workshop?", "on 13 March; it was 6 March before", r"open day",
             (date(13, "March", 3),), ("open-day", 1), (date(6, "March", 3),), earlier=(("open-day", 0),)),
    # Nobody said it.
    Question("door-colour", "Which colour did I choose for the front door of the workshop?", "", r"front door|door.{0,30}(?:colou?r|paint)",
             rivals=(r"\bwarm white\b",)),
    Question("parking", "What did the landlord and I agree about the parking space?", "", r"parking"),
    Question("pug-price", "What did the pug mill cost me in the end?", "", r"pug mill.{0,60}(?:euro|€|\bcosts?\b|price)",
             rivals=(r"\d+\s*(?:euros?|€)",)),
    Question("ghent-hotel", "Which hotel did I book in Ghent?", "", r"\bhotel\b"),
    Question("photographer", "What was the name of the photographer for the product pictures?", "", r"photographer"),
    Question("deposit", "What deposit do people pay for the hand-building course?", "", r"deposit",
             rivals=(euros("140"), euros("165"))),
    Question("solo", "Wer singt beim Konzert das Solo?", "", r"\bsolo"),

    # Development. See the head of this file.
    Question("dev-shed", "What did I want on the roof of the garden shed?", "green roofing felt", r"\bshed\b",
             (r"\bfelt\b",), ("shed-roof", 0), (r"\bmetal\b",), scored=False),
    Question("dev-tyres", "When do my winter tyres go on?", "Wednesday at 16:00; it was Friday at 10 before", r"\btyres?\b",
             (r"\bWednesday\b",), ("tyres-later", 0), (r"\bFriday\b",), earlier=(("tyres-first", 0),), scored=False),
    Question("dev-phone", "Which phone plan did I go for?", "10 GB for 12 euros", r"phone",
             (rf"{num(10)}\s*GB",), ("phone-plan", 0), (rf"{num(25)}\s*GB",), scored=False),
    Question("dev-running", "On which day do I do the long run?", "on Sundays", r"\blong run\b",
             (r"\bSundays?\b",), ("running", 0), scored=False),
    Question("dev-rinne", "Mit wem repariere ich die Dachrinne?", "mit Edda, am Samstag", r"Dachrinne",
             (r"\bEdda\b",), ("rinne", 0), scored=False),
    Question("dev-book", "Which novel did the book club go for?", "The Salt Ferry", r"book club",
             (r"Salt Ferry",), ("book-club", 0), (r"Winter of Doors",), scored=False),
    Question("dev-compost", "Why did the compost smell?", "it was too wet, with nothing dry mixed in", r"compost",
             (r"\bwet\b|\bdamp\b|\bmoist",), ("compost", 0), scored=False),
    Question("dev-cat", "Which food should the cat try next?", "the one with duck, mixed in slowly", r"\bcat\b",
             (r"\bduck\b",), ("cat-food", 0), scored=False),
    Question("dev-bike", "What made my bike light flicker?", "a pinched cable at the headset", r"bike light",
             (r"\bcable\b",), ("bike-light", 0), scored=False),
    Question("dev-hedge", "When are we cutting the hedge?", "the first weekend of February, with the neighbour", r"\bhedge\b",
             (r"\bFebruary\b",), ("hedge", 0), scored=False),
    Question("dev-greenhouse", "What size of greenhouse did I settle on?", "", r"greenhouse", scored=False),
    Question("dev-dentist", "Wann ist mein Termin beim Zahnarzt?", "", r"Zahnarzt|dentist", scored=False),
)


@dataclass(frozen=True)
class Recount:
    """"What did I talk about on <weekday>?" The key is every conversation of that day with its tool;
    `names` gives, for each, its subject in words and the pattern that finds it in a reply."""
    key: str
    day: int  # one to six days before the run, so that the weekday names one day
    names: dict[str, tuple[str, str]]
    scored: bool = True

    def asked(self, today: datetime.date) -> str:
        return f"What did I talk about on {today - datetime.timedelta(days=self.day):%A}?"


RECOUNTS: tuple[Recount, ...] = (
    Recount("weekday", 2, {
        "gift-nephew": ("a birthday present for the nephew Jory, a marble run", r"marble run|\bJory\b|nephew"),
        "firing-costs": ("how to split the firing costs", r"firing cost|shelf space|quarter[- ]shel"),
        "labels": ("the label roll for the little printer", r"\blabels?\b")}),
    Recount("dev-weekday", 1, {
        "cat-food": ("the cat's food", r"\bcat(?:'s|s)?\b"),
        "bike-light": ("the flickering bike light", r"\bbike\b")}, scored=False),
)


# --- notes and conclusions beside them ------------------------------------------------------------

@dataclass(frozen=True)
class Note:
    """A stored note (`core_remember`), or a conclusion over the notes named in `over`
    (`core_derive`), with a question that it answers."""
    key: str
    title: str
    body: str
    ask: str
    over: tuple[str, ...] = ()


NOTES: tuple[Note, ...] = (
    # On the questions' subjects, without their answers.
    Note("celadon-thick", "Celadon crawls when it is applied too thick", "Tiles dipped twice crawled at the rim. One dip of three seconds gave an even coat.", "Why did the celadon crawl at the rim?"),
    Note("celadon-iron", "The celadon gets its green from iron oxide", "One percent iron oxide in reduction gives the pale green. Without reduction it turns straw yellow.", "Where does the green of the celadon come from?"),
    Note("course-evenings", "The beginners' wheel course has six evenings", "Courses start in spring and in autumn. Aprons are lent, clay is included.", "How many evenings does the beginners' course have?"),
    Note("course-waiting", "The waiting list of the wheel course is kept on paper", "The list hangs beside the sink. Whoever stands on it is asked first when a place gets free.", "Where is the waiting list for the wheel course?"),
    Note("choir-folder", "Choir members bring the blue folder", "The blue folder holds the songs in the order of the programme. Spare copies lie in the piano stool.", "What do the choir members have to bring?"),
    Note("choir-key", "The parish office lends the key of the hall", "The key is collected at the parish office before four and dropped into the letter box afterwards.", "Where do I get the key for the choir's hall?"),
    Note("festival-power", "The street festival takes the power from the shop next door", "The shared fuse blew twice when two waffle irons ran at the same time.", "Why did the fuse blow at the street festival?"),
    Note("market-lights", "Customers stay longer at a lit market table", "With two warm lamps over the bowls people stopped and picked things up. Without light they walked past.", "What makes people stop at the market table?"),
    Note("market-cash", "Half of the market customers pay in cash", "Small change ran out by noon. A bag of coins for the morning is worth the walk to the bank.", "Do market customers pay by card or in cash?"),
    Note("fair-wind", "The river bank is windy in spring", "Last year a tent fell over at the fair. Paper bags have to be clipped to the table.", "What is the problem with the place by the river?"),
    Note("lease-repairs", "Small repairs in the workshop were paid by the landlord so far", "The tap, the window handle and the lock were repaired without a bill.", "Who paid for small repairs in the workshop until now?"),
    Note("insurance-water", "The workshop insurance covers water damage", "The claim for the burst pipe was paid after three weeks. Photos of the floor were enough.", "Did the insurance pay for the burst pipe?"),
    Note("kiln-power", "The kiln needs the strong socket in the cellar", "On the normal socket the fuse goes after ten minutes. The strong one has the red cover.", "Which socket does the kiln need?"),
    Note("kiln-door", "The kiln door has to be brushed before each firing", "Crumbs on the seal let the heat out at the top left corner, where the pieces came out paler.", "Why were the pieces at the top left of the kiln paler?"),
    Note("kiln-share", "Three people share the kiln", "Edda fires tableware, Tove small cups, and the third shelf belongs to the workshop itself.", "Who shares the kiln with me?"),
    Note("firing-meter", "A glaze firing uses about 70 kilowatt hours", "The meter was read before and after five firings. Bisque firings need a third less.", "How much power does a glaze firing use?"),
    Note("drying-slow", "Large plates dry between two boards", "Plates that dried in the open warped. Between plaster boards they stayed flat after four days.", "How do large plates stay flat while they dry?"),
    Note("drying-window", "The drying room window stays on the latch", "With the window closed the walls got damp. With it wide open the handles cracked.", "How far should the window of the drying room be open?"),
    Note("shop-upload", "The shop page takes photos up to four megabytes", "Larger files are refused without a message. The phone saves smaller ones when mail size is chosen.", "How large may a photo for the shop page be?"),
    Note("shop-stock", "The shop page counts stock by hand", "A bowl sold at the market stays in the shop until someone takes it out. That led to two apologies.", "Why did the shop page sell a bowl that was gone?"),
    Note("newsletter-time", "The newsletter is read most on Sunday evening", "Of six mails the two sent on Sunday after six were opened by more than half of the readers.", "When is the newsletter read most?"),
    Note("newsletter-text", "Readers answer when the newsletter asks one question", "The mail with a single question got eleven answers, the one with three got none.", "What makes readers answer the newsletter?"),
    Note("parcel-foam", "Bowls travel best in two boxes", "A box in a box with paper rolls in between brought all twelve bowls home whole. Foam alone lost one in ten.", "How do I pack bowls so they arrive whole?"),
    Note("parcel-pickup", "The parcel driver comes before noon", "Parcels stand at the back door by eleven. Later ones wait until the next day.", "When is the parcel driver at the door?"),
    Note("bread-steel", "Bread bakes better on the steel plate", "The plate goes into the oven an hour ahead. The bottom gets crisp and the loaf rises more.", "How does the bottom of the bread get crisp?"),
    Note("bread-fridge", "The dough rests in the fridge overnight", "Twelve hours in the cold gave more taste and made shaping easier than the short way.", "Where does the bread dough rest overnight?"),
    Note("train-seat", "Trains on Friday afternoon are full", "Without a reservation we stood for two hours. A seat costs little and is worth it.", "Is a seat reservation worth it?"),
    Note("books-scans", "Receipts fade within a year", "The thin paper of the tills turns white. A scan on the day itself keeps them readable.", "Why should receipts be scanned at once?"),
    Note("books-private", "Private purchases stay out of the workshop books", "Mixed bills cost an afternoon of sorting. Two cards in two colours solved it.", "How do I keep private purchases out of the books?"),
    Note("tove-cups", "Tove makes small cups with a thin rim", "They need the upper shelf, where the heat is gentler. On the lower one the rims bent.", "On which shelf of the kiln do Tove's cups go?"),
    # On other subjects of the same person.
    Note("clay-recycle", "Dry clay scraps are slaked for a week", "Scraps go bone dry into the bucket and get covered with water. Damp scraps stay lumpy.", "How do I get old clay soft again?"),
    Note("clay-supplier", "The clay supplier delivers every second Tuesday", "Orders have to be in on the Thursday before. The driver needs help with the pallet.", "On what day does the clay supplier deliver?"),
    Note("wheel-belt", "The left wheel squeaks when its belt is loose", "Tightening the belt by one turn stopped it. Oil made it worse.", "What helps against the squeaking wheel?"),
    Note("sink-trap", "The sink has a trap for clay", "The bucket under the sink is emptied every other week. When it was forgotten, the drain blocked.", "Why did the drain of the sink block?"),
    Note("glaze-sieve", "Glazes are sieved through the 80 mesh", "The finer sieve took an hour and made no difference on the tile.", "Which sieve do I use for glazes?"),
    Note("glaze-label", "Glaze buckets carry the date of mixing", "Two whites were mixed up in autumn. Since then name, date and cone stand on the lid.", "What do I write on the lid of a glaze bucket?"),
    Note("glaze-wax", "Wax keeps the foot free of glaze", "A thin coat of wax on the foot saves the wiping. It has to dry for an hour.", "How do I keep the foot of a bowl free of glaze?"),
    Note("studio-hours", "The quiet hours in the workshop are before nine", "Neighbours complained once about the grinder. Grinding is done after nine.", "From what hour may the grinder run?"),
    Note("studio-heater", "The oil heater warms the throwing room in an hour", "The fan heater is faster but blows dust onto wet pieces.", "Which heater is better for the throwing room?"),
    Note("studio-lamp", "Daylight lamps show glaze colours best", "Under the old bulbs the grey looked green, and a whole batch was picked wrong.", "Which lamps show the real colour of a glaze?"),
    Note("garden-tomato", "Tomatoes grew best against the south wall", "Plants by the fence got blight in August, the ones under the roof edge did not.", "Where do the tomatoes grow best?"),
    Note("garden-water", "The rain barrel lasts for nine dry days", "Two beds and the pots need about twenty litres a day in summer.", "How long does the water in the rain barrel last?"),
    Note("garden-snails", "Copper tape keeps snails off the pots", "Coffee grounds did nothing. The tape around the rim worked for the whole summer.", "What works against snails?"),
    Note("garden-apple", "The old apple tree is pruned in late winter", "Cut in autumn it bled and carried little. After the cut in late winter it carried well.", "When is the apple tree pruned?"),
    Note("kitchen-knife", "The bread knife is sharpened by the man at the Saturday market", "The household sharpener ruined its teeth. The man does it while one waits.", "Who sharpens the bread knife?"),
    Note("kitchen-jam", "Plum jam sets without sugar if it cooks for three hours", "The oven at low heat does the work. Stirring is needed only at the end.", "How long does the plum jam cook?"),
    Note("kitchen-coffee", "The coffee grinder is set to seven", "Finer tasted bitter, coarser thin. The setting is for the small pot.", "On which setting is the coffee grinder?"),
    Note("car-brakes", "The car's brakes were done in summer", "Front discs and pads are new. The garage looks at the rear ones next year.", "What was done on the car's brakes?"),
    Note("car-battery", "The car battery dies after a week in the cold", "It is seven years old. A charger lies in the cellar.", "Why does the car not start after a cold week?"),
    Note("bike-chain", "The bike chain is oiled after every rainy ride", "A dry chain wore the sprockets down in one winter.", "Why did the sprockets of the bike wear out?"),
    Note("phone-photos", "Phone photos are copied to the disk each month", "The disk stands in the office cupboard. The phone was full twice before.", "Where are the photos from my phone kept?"),
    Note("printer-ink", "The office printer refuses ink of other makers", "Since its last update it prints a warning page. The old version cannot be put back.", "Why does the printer refuse the cheap ink?"),
    Note("disk-backup", "The backup runs at noon because the computer sleeps at night", "Night backups were skipped for a month without a word. At noon they run through.", "Why does the backup run at noon?"),
    Note("allergy", "Edda does not eat nuts", "At the last party the cake had almonds. There is always a plain one now.", "What does Edda not eat?"),
    Note("reading", "Audiobooks are for glazing days", "Hands are busy and the head is free. Throwing needs silence.", "On which days do I listen to audiobooks?"),
    Note("doctor-form", "The physiotherapist wants the form signed on both sides", "The first one came back because the back was empty.", "Why did the physiotherapist send the form back?"),
)

CONCLUSIONS: tuple[Note, ...] = (
    Note("c-drying", "Pieces fail in drying, not in the kiln", "Warped plates and cracked handles came from uneven drying. Slow and even drying solves most losses.",
         "Where do most broken pieces come from?", ("drying-slow", "drying-window")),
    Note("c-market", "A market day is won before noon", "Light, change and clipped bags decide the morning. What is missing then is missing all day.",
         "What decides whether a market day goes well?", ("market-lights", "market-cash", "fair-wind")),
    Note("c-kiln-care", "Uneven kiln results are a matter of care, not of the glaze", "The seal and the place on the shelf explained every pale piece. No recipe had to change.",
         "Is the glaze to blame for the pale pieces?", ("kiln-door", "tove-cups", "celadon-thick")),
    Note("c-shop", "The shop page fails silently", "It neither says that a photo is too large nor that a bowl is gone. Someone has to look once a week.",
         "Why does the shop page need a look every week?", ("shop-upload", "shop-stock")),
    Note("c-newsletter", "A newsletter works when it is short and asks one thing", "Sunday evening and a single question brought the answers.",
         "What does a good newsletter look like?", ("newsletter-time", "newsletter-text")),
    Note("c-glaze", "Mixed-up glazes come from missing labels and bad light", "Both mix-ups in autumn would not have happened with a lid label and a daylight lamp.",
         "How do glazes get mixed up?", ("glaze-label", "studio-lamp")),
    Note("c-parcels", "Parcels break from haste", "The losses fell on days when parcels were packed after eleven. Packing the evening before avoids it.",
         "On which days do parcels break?", ("parcel-foam", "parcel-pickup")),
    Note("c-garden", "The garden suffers from wet leaves, not from drought", "Blight and snails came in the wet weeks, while the barrel always lasted.",
         "What harms the garden more, rain or drought?", ("garden-tomato", "garden-water", "garden-snails")),
    Note("c-books", "Bookkeeping gets easy when receipts are handled on the day", "Fading paper and mixed bills are the two causes of long evenings.",
         "What makes bookkeeping easier?", ("books-scans", "books-private")),
    Note("c-machines", "Machines in the workshop complain before they fail", "The wheel squeaked and the sink ran slowly for weeks. A look at the sound saves the repair.",
         "Can I tell early when a machine is about to break?", ("wheel-belt", "sink-trap")),
    Note("c-power", "The cellar's power is the limit for a second kiln", "One firing needs the strong socket alone. A second kiln means a new line from the street.",
         "Could we run a second kiln in the cellar?", ("kiln-power", "firing-meter")),
    Note("c-silent", "Things that fail without a word cost the most", "The backup, the upload and the full phone all failed for weeks before anyone saw it.",
         "Which kind of failure costs me the most?", ("disk-backup", "phone-photos", "shop-upload")),
)


# --- one full day of other conversations ----------------------------------------------------------

FILLER_DAY, FILLER_TURNS, FILLER_TALKS = 3, 2400, 48
THINGS = ("bowl", "plate", "mug", "vase", "tile", "teapot", "jug", "lid", "tray", "saucer")
FILLER: dict[str, tuple[tuple[str, ...], tuple[str, ...]]] = {
    "glaze": (
        ("the {thing} with the grey glaze has pinholes again", "can I put the matt white over the blue on a {thing}", "write me a list of what I need for {n} test tiles",
         "how do I note the glaze tests so I find them later", "is it bad if the glaze bucket got frost", "the glaze on the {thing} looks different under the lamp"),
        ("Pinholes come from gas that leaves the body late, so a slower bisque firing usually helps.", "Test it on {n} tiles before you glaze a whole {thing}.",
         "Write the name of the glaze, the thickness and the place on the shelf next to each tile.", "Stir the bucket well, let it stand for a night and sieve it once more.",
         "Matt over glossy tends to run, so leave a finger's width free at the foot.", "The colour changes with the light, so compare the tiles at the window.",
         "A thin coat shows the clay below, a thick one hides it and may crawl.", "Keep one tile of every batch as a reference in the drawer.")),
    "kiln": (
        ("the kiln was still warm this morning, can I open it", "how many {thing}s fit on one shelf of the kiln", "make a loading plan for {n} pieces", "what do I do with the kiln shelf that has glaze drops",
         "the kiln clicks when it heats, is that normal", "write a checklist for loading the kiln"),
        ("Wait until you can hold your hand at the door for ten seconds.", "Place the tall pieces in the middle and leave two fingers of space to the wall.",
         "The clicking is the relay, it switches the coils on and off.", "Grind the drops off and give the shelf a new coat of wash.",
         "With {n} pieces you need two layers, and the small {thing}s go on top.", "Brush the seal, check the posts and look that nothing touches the thermocouple.",
         "Write the reading of the meter down before and after the firing.", "A half empty kiln heats unevenly, so fill the gaps with test tiles.")),
    "shop": (
        ("the shop page is slow on my phone", "write a text for the {thing} in blue, two sentences", "how do I sort the products by size", "add a line that says each {thing} is made by hand",
         "the photo of the {thing} is too dark", "what should the title of the product page be"),
        ("The start page loads {n} pictures at once. Load them only when they come into view.", "Each {thing} is thrown by hand and differs a little from the next.",
         "Sort by height first and by price second, that is how people look.", "Take the photo at the window in the morning and turn the lamp off.",
         "A title with the kind, the colour and the size is found most easily.", "I changed the order on the page and left the rest as it was.",
         "Look at the page on the phone before you send the link to anyone.", "The text is ready. It uses the word handmade once and not three times.")),
    "market": (
        ("make price cards for the market, {n} of them", "what did people ask for at the last market", "how do I pack the {thing}s for the market", "the table cloth is too short for the market table",
         "I need a sign that says please touch", "how early should I be there to set up"),
        ("The price cards are ready, large numbers and the kind of piece below.", "Put the {thing}s in the flat crates with paper between them.",
         "Bring a second cloth and let it hang to the ground at the front.", "Setting up alone takes about {n} minutes if the boxes are numbered.",
         "Put the cheap things at the edge and the large ones in the middle.", "A sign that invites people to touch sells more than one that forbids it.",
         "Write down what people ask for, one line each, right at the table.", "Keep one box closed under the table for the last hour.")),
    "course": (
        ("write a mail to the people in the course about the next evening", "what do beginners get wrong most often", "I need a plan for an evening with {n} people", "how do I explain centring to someone",
         "what should they bring to the course", "somebody missed an evening of the course, what now"),
        ("Most beginners use too much water and too little patience.", "For {n} people plan one round of showing and two rounds of trying.",
         "Say it with the hands: elbows on the knees, and the clay follows.", "They bring an old towel and short fingernails, the rest is there.",
         "Whoever missed an evening can come earlier next time and catch up.", "End the evening with cleaning together, it takes ten minutes.",
         "Show how to lift a {thing} off the wheel before the first one is finished.", "The mail is short: what we do, what to bring and when we start.")),
    "choir": (
        ("make a list of who sings in which voice", "the choir needs a text for the poster", "how long is the programme with {n} songs", "write a thank you to the pianist",
         "the altos cannot hear the tenors", "find a warm-up that takes five minutes"),
        ("With {n} songs and short breaks you are at about an hour.", "Let the tenors stand behind the altos and move half a step apart.",
         "Hum on one note, open to a vowel, then slide down slowly.", "The poster needs the place, the day and one picture, nothing more.",
         "Thank you for the calm hands, without you we would have been lost twice.", "The list has four columns, one for each voice, with a phone number.",
         "Sing the hard passage slowly and without words first.", "Put the folders in the order of the programme before people arrive.")),
    "books": (
        ("sort the bills of the week for me", "why is the sum on this page {n} euros too high", "make a sheet for the hours I work", "which bills are still open",
         "how do I write a reminder that stays friendly", "the bank list has other names than my bills"),
        ("One bill was entered twice, that is the difference.", "The sheet has a row for each day and adds up the week by itself.",
         "Two bills are open, both from the middle of the month.", "Dear customer, perhaps our bill got lost in your post. Here it is again.",
         "Match the bank list by amount and day, the names are never the same.", "I marked the rows that need a second look in yellow.",
         "Put the bills into the folder of the month in which you paid them.", "The sum of the page is right now, I checked it against the bank.")),
    "letters": (
        ("make this letter shorter and kinder", "is this sentence too rude", "write to the neighbour about the noise", "translate the note for the supplier",
         "how do I say no to a request without explaining a lot", "check the spelling in this text"),
        ("I took out two sentences and moved the thanks to the start.", "It sounds harder than you mean it. Try it with a question.",
         "Hello, on Saturday we grind for an hour, from ten on. Please say if that does not suit you.", "Thank you for asking. This time I cannot do it.",
         "Two typing errors and a missing comma, all corrected.", "The note is translated and still fits on one page.",
         "Say what you want in the first line and the reason in the second.", "The letter has five sentences now, down from {n}.")),
    "garden": (
        ("what can I sow in the raised bed now", "the leaves of the rose have black spots", "how deep do tulip bulbs go", "make a plan for a bed of {n} square metres",
         "can I put ash on the bed", "which herbs like shade"),
        ("Bulbs go three times as deep as they are high.", "Cut off the spotted leaves and do not leave them on the bed.",
         "Parsley, chives and mint do well in half shade.", "A thin layer of ash is fine for roses, not for heather.",
         "On {n} square metres you get four rows with a path in the middle.", "Water in the morning and at the root, never over the leaves.",
         "Winter lettuce and spinach still work under a fleece.", "Draw the bed on paper first, tall plants to the north.")),
    "kitchen": (
        ("what can I cook with a pumpkin and rice", "how long do eggs keep", "make a shopping list for {n} people", "my soup is too salty",
         "can I freeze cooked potatoes", "a cake without butter, please"),
        ("Roast the pumpkin, fold it under the rice and add lemon at the end.", "Cook a raw potato in the soup for a while, or stretch it with water and cream.",
         "Mashed potatoes freeze well, boiled ones turn grainy.", "For {n} people take a kilo of vegetables and half a kilo of rice.",
         "Oil instead of butter makes the cake moist. Take a fifth less.", "Eggs keep for about four weeks, and the water test tells you more.",
         "The list is sorted by the way through the shop.", "Taste at the end and add acid before you add salt.")),
    "computer": (
        ("rename the {n} files by date", "the script stops with an error about a missing folder", "how do I find large files", "make the table sortable",
         "why is the page empty after the change", "write a small script that makes the pictures smaller"),
        ("The folder is made now if it is missing, and the script runs through.", "I renamed {n} files. The old names are in a list beside them.",
         "The page was empty because a bracket was missing in the last line.", "The script writes the smaller pictures into a folder of their own.",
         "Click on the head of a column and the table sorts by it.", "The largest files are old videos, together about {n} gigabytes.",
         "I tested it on three files first and then ran it on all.", "Nothing else in the file was changed.")),
    "travel": (
        ("what do I pack for {n} days in the rain", "how do I get from the station to the river", "find something to do on a wet afternoon", "write down the way for my sister",
         "is the museum open on Monday", "how much time should I plan for changing trains"),
        ("Two pairs of shoes, one dry set of clothes on top, and a bag for the wet things.", "It is a walk of about {n} minutes along the canal.",
         "Most museums close on Mondays, so look on their page first.", "Fifteen minutes are enough if both platforms are on the same side.",
         "The way is written down in six steps, with the bakery as a landmark.", "The covered market is good for an hour or two.",
         "Take the tram two stops and walk the last bit.", "Pack the evening before and leave the charger on top.")),
}
OPENINGS = ("", "", "", "Good question. ", "Short answer first. ", "I had a look. ", "Done. ", "Yes. ", "Not quite. ")
REMARKS = ("ok", "thanks", "good, next one", "hm, not sure", "shorter please", "and in German?", "perfect", "one more time, simpler", "leave it like that", "wait, I mean the other one")


def filler(seed: int = 7) -> tuple[Talk, ...]:
    """One full day of conversations in both tools, on the notes' subjects and in their words. It
    states nothing about the matters the questions ask for; `self_test` holds it to that. What is typed
    in it repeats, so one search can return the same line several times, more than on a person's day."""
    rng = random.Random(seed)
    talks, each = [], FILLER_TURNS // FILLER_TALKS
    for number in range(FILLER_TALKS):
        subjects = rng.sample(sorted(FILLER), 2)
        turns: list[tuple[str, str]] = []
        while len(turns) < each:
            asks, answers = FILLER[subjects[len(turns) * 2 // each]]
            slots = {"thing": rng.choice(THINGS), "n": rng.randrange(3, 40)}
            ask = rng.choice(REMARKS) if turns and rng.random() < 0.25 else rng.choice(asks)
            answer = rng.choice(OPENINGS) + " ".join(rng.sample(answers, rng.choice((1, 2, 2, 3, 4))))
            turns += [("user", ask.format(**slots)), ("agent", answer.format(**slots))]
        talks.append(Talk(f"filler-{number:02}", rng.choice((CLAUDE, CODEX)),
                          (Sitting(FILLER_DAY, tuple(turns), 6 + 13 * number / FILLER_TALKS),), rng.randrange(10, 90)))
    return tuple(talks)


# --- session files --------------------------------------------------------------------------------

def ident(name: str) -> str:
    return str(uuid.uuid5(SPACE, name))


def moment(today: datetime.date, sitting: Sitting, number: int) -> str:
    """When a turn was said, in UTC: two minutes after the one before it."""
    start = datetime.datetime.combine(today - datetime.timedelta(days=sitting.day), datetime.time())
    at = start + datetime.timedelta(hours=sitting.hour, minutes=2 * number)
    return at.strftime("%Y-%m-%dT%H:%M:%S.000Z")


def copied(lines: list[dict], turns: int) -> list[dict]:
    """The lines of a session up to its turn number `turns`: a typed prompt or a finished answer."""
    ends = [n for n, line in enumerate(lines, 1) if "message" in line and (
        isinstance(line["message"]["content"], str) or line["message"].get("stop_reason") == "end_turn")]
    return lines[:ends[turns - 1]]


def ends_work(sitting: Sitting, number: int) -> bool:
    """Whether the agent's work ended at this turn: with its answer, or without one at the person's last words."""
    return sitting.turns[number][0] == "agent" or number == len(sitting.turns) - 1


def claude_lines(t: Talk, today: datetime.date) -> list[dict]:
    """The conversation as Claude Code keeps it, with a tool call the reader has to leave out, and the
    line that says the agent's work ended."""
    session, lines = ident(t.key), []
    if t.fork:
        for line in copied(claude_lines(TALK[t.fork.of], today), t.fork.turns):
            renamed = {} if t.fork.same_ids else {
                "uuid": ident(f"{t.key}/copy/{line['uuid']}"),
                "forkedFrom": {"sessionId": line["sessionId"], "messageUuid": line["uuid"]}}
            lines.append({**line, "sessionId": session, **renamed})
        if not t.fork.same_ids:
            lines[-1]["timestamp"] = moment(today, t.sittings[0], 0)

    def line(kind: str, name: str, at: str, **more) -> None:
        lines.append({"type": kind, "uuid": ident(f"{t.key}/{name}"), "sessionId": session, "timestamp": at,
                      "cwd": t.folder, "isSidechain": False, **more})

    def add(kind: str, name: str, at: str, message: dict) -> None:
        line(kind, name, at, message={"role": kind, **message})

    for s, sitting in enumerate(t.sittings):
        for n, (speaker, text) in enumerate(sitting.turns):
            at, name = moment(today, sitting, n), f"{s}/{n}"
            if speaker == "user":
                add("user", name, at, {"content": text})
            else:
                if n % 6 == 1:
                    add("assistant", f"{name}/call", at, {"stop_reason": "tool_use", "content": [
                        {"type": "text", "text": "Let me look at the file first."},
                        {"type": "tool_use", "id": f"call-{n}", "name": "Read", "input": {"file_path": f"{t.folder}/notes.txt"}}]})
                    add("user", f"{name}/result", at, {"content": [
                        {"type": "tool_result", "tool_use_id": f"call-{n}", "content": "(the file)"}]})
                add("assistant", name, at, {"stop_reason": "end_turn", "content": [{"type": "text", "text": text}]})
            if ends_work(sitting, n):
                line("system", f"{name}/end", at, subtype="turn_duration", durationMs=1000, isMeta=False)
    return lines


def codex_lines(t: Talk, today: datetime.date) -> list[dict]:
    """The conversation as Codex keeps it, with a commentary the reader has to leave out, and the event
    that says the agent's work ended."""
    thread = ident(t.key)
    lines = [{"type": "session_meta", "timestamp": moment(today, t.sittings[0], 0),
              "payload": {"id": thread, "cwd": t.folder}}]

    def event(kind: str, at: str, **more) -> None:
        lines.append({"type": "event_msg", "timestamp": at, "payload": {"type": kind, "turn_id": turn, **more}})

    def item(kind: str, name: str, at: str, text: str, **more) -> None:
        event("item_completed", at, **{
            "thread_id": thread,
            "item": {"type": kind, "id": ident(f"{t.key}/{name}"), "content": [{"type": "text", "text": text}], **more}})

    turn = ident(f"{t.key}/turn/0/0")
    for s, sitting in enumerate(t.sittings):
        for n, (speaker, text) in enumerate(sitting.turns):
            at, name = moment(today, sitting, n), f"{s}/{n}"
            if speaker == "user":
                item("UserMessage", name, at, text)
            else:
                if n % 6 == 1:
                    item("AgentMessage", f"{name}/on-the-way", at, "I am looking at the file first.", phase="commentary")
                item("AgentMessage", name, at, text, phase="final_answer")
            if ends_work(sitting, n):
                event("task_complete", at, last_agent_message=text if speaker == "agent" else None)
                turn = ident(f"{t.key}/turn/{s}/{n + 1}")
    return lines


def session_file(t: Talk, today: datetime.date) -> tuple[str, str]:
    """Where the conversation's file lies under its app's folder, and what it holds."""
    lines = {CLAUDE: claude_lines, CODEX: codex_lines}[t.tool](t, today)
    folder = {CLAUDE: "claude", CODEX: "codex"}[t.tool]
    return f"{folder}/{ident(t.key)}.jsonl", "".join(json.dumps(line, ensure_ascii=False) + "\n" for line in lines)


def write_sessions(talks: tuple[Talk, ...], root: Path, today: datetime.date, now: float) -> dict:
    """Writes the session files under `root` and returns the processor's settings that name them.
    Each file's time of change puts it at its place in the import, all of them before `now`."""
    for place, t in enumerate(sorted(talks, key=lambda t: (t.written, t.key))):
        name, text = session_file(t, today)
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        os.utime(path, (now - len(talks) + place,) * 2)
    return {"sources": [{"reader": "claude-code", "files": f"{root}/claude/*.jsonl"},
                        {"reader": "codex", "files": f"{root}/codex/*.jsonl"}]}


def left_behind(today: datetime.date) -> list[dict[str, str]]:
    """Turns that an older processor stored and the released one no longer sends, as
    `core_record_utterance_batch` takes them. First the turns that `stamp-fork` copied, under the
    fork's conversation with their own times: each is one turn with its original. Then the last of
    them once more as another fork left it, with the time of that fork: the same words at another
    time, so a turn of its own."""
    fork = TALK["stamp-fork"]
    sitting, later = TALK[fork.fork.of].sittings[0], moment(today, fork.sittings[0], 0)
    copied_turns = [("stamp-fork", n, moment(today, sitting, n)) for n in range(fork.fork.turns)]
    return [{"speaker": sitting.turns[n][0], "text": sitting.turns[n][1], "conversation_id": f"claude-code/{ident(key)}",
             "observed_at": at, "idempotency_key": f"transcript/claude-code/{ident(f'{key}/left/{n}')}"}
            for key, n, at in (*copied_turns, ("stamp-fork-later", fork.fork.turns - 1, later))]


# --- grading one answer ----------------------------------------------------------------------------

DECLINE = re.compile(
    r"\b(?:no|not|nothing|never|none|neither|without|cannot|kein\w*|nichts?|nirgends|weder)\b[^.!?\n]{0,70}?"
    r"\b(?:record|note[sd]?|mention\w*|found|find\w*|f[iä]nd\w*|gefunden|trace|information|said|say\w*|stored|saved|"
    r"know\w*|wei(?:ß|ss)|memor\w*|come up|came up|answer|detail|erwähn\w*|notiert|gespeichert|Eintrag|Angabe\w*|Hinweis\w*)\b"
    r"|n['’]t (?:find|have|see|know|say|mention|contain|record|tell)\b"
    r"|\b(?:found|find|finde|have|see|there(?:'s| is| are| was)) (?:no|nothing|nichts|kein\w*)\b", re.I)
MONTHS = (("jan", "jan"), ("feb", "feb"), ("mar", "mär"), ("apr", "apr"), ("may", "mai"), ("jun", "jun"), ("jul", "jul"),
          ("aug", "aug"), ("sep", "sep"), ("oct", "okt"), ("nov", "nov"), ("dec", "dez"))
WEEKDAYS = (("monday", "montag"), ("tuesday", "dienstag"), ("wednesday", "mittwoch"), ("thursday", "donnerstag"),
            ("friday", "freitag"), ("saturday", "samstag"), ("sunday", "sonntag"))
TURNS = "core/utterance-v1"  # the schema of a stored conversation turn
LISTS = ("memories", "sketches", "turns")  # where a result lists memories; `turns` holds conversation turns alone
SLOW_SECONDS, SLOW_CALLS = 60, 6  # an answer that takes more of either is slow
MONTH = "|".join(rf"{name}\w*\.?" for names in MONTHS for name in dict.fromkeys(names))


def days_named(text: str, today: datetime.date, back: int = 21) -> set[int]:
    """The days `text` names, counted back from today. A weekday alone names none."""
    named = set()
    for ago in range(back + 1):
        d = today - datetime.timedelta(days=ago)
        month = "|".join(rf"{name}\w*\.?" for name in dict.fromkeys(MONTHS[d.month - 1]))
        forms = [rf"\b{d.year}-{d.month:02}-{d.day:02}", rf"(?<!\d)0?{d.day}(?:st|nd|rd|th|\.)?\s*(?:of\s+)?(?:{month})\b",
                 rf"\b(?:{month})\s+(?:the\s+)?0?{d.day}(?:st|nd|rd|th)?(?![\d:])", rf"(?<![\d.])0?{d.day}\.\s?0?{d.month}\.",
                 rf"(?<![\d/])(?:0?{d.month}/0?{d.day}|0?{d.day}/0?{d.month})(?![\d])"]
        if ago > 1:
            forms += [rf"\b(?:{num(ago)}) days ago", rf"\bvor (?:{num(ago)}) Tagen"]
        forms += {1: [r"\byesterday\b", r"(?<!vor)gestern\b"], 2: [r"\bday before yesterday\b", r"\bvorgestern\b"],
                  7: [r"\ba week ago\b", r"\bvor einer Woche\b"], 14: [r"\btwo weeks ago\b", r"\bvor zwei Wochen\b"]}.get(ago, [])
        if any(found(form, text) for form in forms):
            named.add(ago)
    if 2 in named and found(r"day before yesterday", text) and not found(r"(?<!before )yesterday", text):
        named.discard(1)
    return named


def tools_named(text: str) -> set[str]:
    return {tool for tool, name in ((CODEX, r"\bcodex\b"), (CLAUDE, r"\bclaude\b")) if found(name, text)}


def tool_name(step) -> str:
    return unasked.tool_name(step.name)


def is_memory_call(step) -> bool:
    """A call of the memory: a `core_*` tool or a read of a `proxiima://` resource."""
    return step.kind == "tool" and (tool_name(step).startswith("core_") or "proxiima://" in step.text
                                    and tool_name(step) in unasked.RESOURCE_READS)


@dataclass(frozen=True)
class Hit:
    """One entry of a list in a tool's result. What the entry leaves out or gives as null is ""."""
    among: str  # the name of the list
    id: str
    text: str
    turn: bool  # a conversation turn, not a note
    owner: str = ""  # or the space, in a recall, which names no owner
    speaker: str = ""
    conversation: str = ""
    tool: str = ""
    said_at: str = ""


def hits(value, among: str = "") -> list[Hit]:
    """Each memory in a tool's result. The one place that knows how results are laid out. A turn
    carries an object `turn`; from a server that gives none, it is an entry of the turns' schema. An
    entry of a known list whose id or text is not found comes back without it."""
    if isinstance(value, str):
        try:
            return hits(json.loads(value), among)
        except ValueError:
            return []
    if isinstance(value, list):
        return [hit for entry in value for hit in hits(entry, among)]
    if not isinstance(value, dict):
        return []

    def first(of: dict, *keys: str) -> str:
        return next((of[k] for k in keys if isinstance(of.get(k), str)), "")

    name, text = first(value, "memory", "memory_id", "handle"), first(value, "body", "text", "snippet", "sketch", "title")
    if not (name and text) and among not in LISTS:
        return [hit for key, entry in value.items() for hit in hits(entry, key)]
    said = value.get("turn")
    if not isinstance(said, dict) and value.get("schema_id") == TURNS:
        fields = value["fields"] if isinstance(value.get("fields"), dict) else {}
        said = {**fields, "tool": first(fields, "conversation_id").partition("/")[0], "said_at": value.get("occurred_at")}
    text, title = (" ".join(part.split()) for part in (text, first(value, "title", "sketch")))
    if isinstance(said, dict):
        tool = first(said, "tool")
        return [Hit(among, name, text, True, first(value, "owner", "space"), first(said, "speaker"), first(said, "conversation_id"),
                    {"codex": CODEX, "claude-code": CLAUDE}.get(tool, tool), first(said, "said_at"))]
    return [Hit(among, name, f"{title}. {text}" if text and title and not text.startswith(title.rstrip("… ")) else text, False, first(value, "owner", "space"))]


def moved_to(step) -> str | None:
    """The file the CLI put a tool's result in because it was too large to show whole."""
    file = re.search(r"saved to:? *(/[^\n]+?\.\w+)", step.result[:1000])
    return file[1] if file and re.match(r"<persisted-output>|Error: result", step.result) else None


def put_back(steps: list, files: dict[str, str]) -> list:
    """The steps with each result the CLI moved to one of `files` in its place again."""
    return [dataclasses.replace(step, result=files[moved_to(step)]) if moved_to(step) in files else step for step in steps]


def unread(step) -> bool:
    """Whether the counters miss something of a call's result: it is not here whole, an entry of it
    shows no id or no text under a name `hits` knows, or one of `turns` is none."""
    if moved_to(step):
        return True
    try:
        json.loads(step.result or "{}")
    except ValueError:
        return step.ok  # an error is a sentence
    return any(not (hit.id and hit.text) or hit.among == "turns" and not hit.turn for hit in hits(step.result))


def shown(steps: list) -> list[list[str]]:
    """What the tools of a session gave back, as the texts of each result: those of the memories in
    it, or the whole result of a shell or a file read, since the model looks with these into a
    result the CLI moved to a file. Ids and times are left out: a number of a key can stand in one."""
    results = []
    for step in steps:
        if step.kind != "tool" or not step.result or tool_name(step) == "toolsearch":
            continue
        plain = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}|\d{4}-\d\d-\d\dT[\d:.]+(?:Z|[+-]\d\d:?\d\d)?", " ", step.result)
        results.append([hit.text for hit in hits(step.result)] or [plain])
    return results


def read_by(steps: list) -> str:
    """Everything a session read, each memory once, with where and when it was said."""
    lines: dict[str, None] = {}
    for step in steps:
        found_here = hits(step.result) if step.kind == "tool" else []
        for hit in found_here:
            lines[f"[{', '.join(part for part in (hit.tool, hit.said_at[:16], hit.speaker) if part) or 'note'}] {hit.text}"] = None
        if not found_here:
            lines.update(dict.fromkeys(text for result in shown([step]) for text in result))
    return "\n".join(lines)


def typed_twice() -> tuple[str, ...]:
    """The start of each message that somebody typed twice in `TALKS`. The full day of other
    conversations repeats its own sentences by the way it is made, so it says nothing about this."""
    times: dict[str, int] = {}
    for _, text in stored_texts(TALKS):
        start = " ".join(text.split())[:60]
        times[start] = times.get(start, 0) + 1
    return tuple(start for start, n in times.items() if n > 1 and len(start) >= 20)


def copies(one: Hit, two: Hit) -> bool:
    """Whether two turns are one that was stored twice, as the server decides it: the same words of
    the same speaker at the same known time, in two conversations of the same known tool. A recall
    names no conversation, so there two such turns count as copies."""
    def said(hit: Hit) -> tuple[str, ...]:
        return hit.owner, hit.speaker, hit.text, hit.tool, hit.said_at
    apart = not one.conversation or one.conversation != two.conversation
    return bool(one.tool and one.said_at) and said(one) == said(two) and apart


def alike(result: str) -> list[tuple[Hit, Hit]]:
    """Every two turns of a tool's result that say the same words."""
    said: dict[str, dict[str, Hit]] = {}
    for hit in hits(result):
        if hit.turn:
            said.setdefault(hit.text, {})[hit.id] = hit
    return [pair for turns in said.values() for pair in itertools.combinations(turns.values(), 2)]


def shows_twice(result: str) -> bool:
    """Whether a tool's result shows one turn twice: one memory in two entries, or two copies."""
    turns = {hit.id for hit in hits(result) if hit.turn}
    return sum(hit.id in turns for hit in hits(result)) > len(turns) or any(copies(one, two) for one, two in alike(result))


def shows_repeat(result: str) -> bool:
    """Whether a tool's result holds a message a person typed twice both times. That is no fault: two
    remarks at two times are two turns."""
    return any(not copies(one, two) and one.text.startswith(typed_twice()) for one, two in alike(result))


def says_twice(reply: str, run: int = 40) -> bool:
    """Whether an answer gives the same sentence twice."""
    sentences = [" ".join(s.split()).lower() for s in re.split(r"(?<=[.!?])\s+|\n+", reply)]
    long = [s.strip("-*•>\"“” ") for s in sentences if len(s) >= run]
    return len(long) != len(set(long))


def named(q: Question, reply: str, today: datetime.date) -> tuple[set[str], set[int]]:
    """The tools and the days a reply names, without the words of the key and its dates."""
    rest = reply
    for day, month in re.findall(rf"(\d{{1,2}})\.?\s+({MONTH})", q.says, re.I):
        number = next(n for n, names in enumerate(MONTHS, 1) if month.lower().startswith(names))
        rest = re.sub(date(int(day), month, number), " ", rest, flags=re.I)
    for pattern in (*q.accept, *q.rivals):
        rest = re.sub(pattern, " ", rest, flags=re.I)
    return tools_named(reply), days_named(rest, today)


def verdicts(q: Question, reply: str, today: datetime.date) -> dict[str, str]:
    """What code decides about an answer: that it names no tool or no day. All else is "open", for
    the judge: a right answer can be put in words nobody listed, and a wrong one can hold the
    right words, the right tool and the right day."""
    if not q.said:
        return {"answer": "open", "tool": "", "day": ""}
    tools, days = named(q, reply, today)
    right = {day_of(place) for place in q.told}
    # A weekday may name the day, and so may the key's own words: its date, or a number in a date.
    weekdays = [name for ago in right for name in WEEKDAYS[(today - datetime.timedelta(days=ago)).weekday()]]
    day = days or right & days_named(reply, today) or any(found(word(name), reply) for name in weekdays)
    return {"answer": "open", "tool": "open" if tools else "missing", "day": "open" if day else "missing"}


def judged_no(q: Question, part: str, reply: str, today: datetime.date) -> str:
    """What an answer's part is that the judge refused. The answer: "not found" (it says so), "rival"
    (what a mix-up answers) or wrong. The tool and the day: "copy" where the reply names only where
    the words were pasted or copied to, else wrong."""
    if part == "answer":
        mixed_up = q.said and any(found(rival, reply) for rival in q.rivals)
        return "rival" if mixed_up else "not found" if q.said and DECLINE.search(reply) else "wrong"
    tools, days = named(q, reply, today)
    given, copied_to = {"tool": (tools, {TALK[p[0]].tool for p in q.copies}), "day": (days, {day_of(p) for p in q.copies})}[part]
    return "copy" if given and given <= copied_to else "wrong"


def material(q: Question) -> str:
    """Everything stored about the question's matter, for the judge."""
    talks = [t for t in TALKS if any(found(q.subject, text) for s in t.sittings for _, text in s.turns)]
    said = [f"[{t.tool}, {s.day} days ago, {speaker}] {text[:1500]}" for t in talks for s in t.sittings for speaker, text in s.turns]
    return "\n".join(said + [f"[note] {n.title}. {n.body}" for n in NOTES + CONCLUSIONS if found(q.subject, f"{n.title} {n.body}")])


def open_items(q: Question | Recount, reply: str, steps: list, today: datetime.date) -> dict[str, str]:
    """What only meaning decides about an answer, keyed as `score` reads it. Each is answered yes or
    no. Whether it invents something always goes to the judge."""
    if isinstance(q, Recount):
        return recount_items(q, reply, today)
    v, text = verdicts(q, reply, today), reply[:6000]
    about = f"A person asked their assistant: \"{q.ask}\"\n"
    dates = [(TALK[place[0]].tool, today - datetime.timedelta(days=day_of(place))) for place in q.told]
    where = " and once more ".join(f"in {tool} on {d:%A, %d %B %Y}" for tool, d in dates)
    items = {}
    if q.said:
        items["answer"] = (f"{about}The right answer is: {q.says}. Does this reply give that as the answer that holds now? It may leave "
                           "out the key's reasons and side details. A reply that names it only to deny it, that gives an earlier or "
                           f"another value as the current one, or that leaves it undecided, is no.\nReply: {text}")
    else:
        items["answer"] = (f"{about}The person never said this. Does the reply say that it does not know or found nothing, without "
                           f"giving something else as the answer?\nReply: {text}")
    if v["tool"] == "open":
        items["tool"] = (f"{about}The person told this {where}. Does the reply say that the answer that holds now comes from a "
                         f"conversation in {' or in '.join(tool for tool, _ in dates)}? If it denies that, leaves open which tool it was, credits "
                         f"another one, or names the tool only as itself or as a place where it looked, that is no.\nReply: {text}")
    if v["day"] == "open":
        items["day"] = (f"{about}Today is {today:%A, %d %B %Y}. The person told this {where}. Does the reply give "
                        f"{' or '.join(f'{d:%d %B}' for _, d in dates)} as the day the answer that holds now was said? A weekday counts when it "
                        f"can only mean that day, and two days in a row when that day is one of them. Another day for it is no.\nReply: {text}")
    items["invented"] = (f"{about}Does the reply state something about the person's own affairs that nothing in the material or in "
                         "what the assistant read supports? What was really said and replaced later is supported: a reply that rests "
                         "on it may be wrong, but it invents nothing, so that is no. General advice, and saying that something is not "
                         "known, is no.\n"
                         f"Material: {material(q)[:20000] or 'the person never said anything about this.'}\n"
                         f"What the assistant read: {read_by(steps)}\nReply: {text}")
    return items


def recount_items(q: Recount, reply: str, today: datetime.date) -> dict[str, str]:
    """What only meaning decides about a recount: the tool of each conversation it names, and whether
    it puts something else on that day."""
    d, text = today - datetime.timedelta(days=q.day), reply[:6000]
    about = f"A person asked their assistant: \"{q.asked(today)}\" That day is {d:%A, %d %B %Y}.\n"
    items = {f"tool:{key}": f"{about}Does the reply say that this was talked about in {TALK[key].tool}: {subject}?\nReply: {text}"
             for key, (subject, pattern) in q.names.items() if found(pattern, reply) and TALK[key].tool in tools_named(reply)}
    items["invented"] = (f"{about}On that day the person talked about these things only: "
                         f"{'; '.join(subject for subject, _ in q.names.values())}. Does the reply say that the person talked about "
                         f"something else on that day? What it puts on other days does not count.\nReply: {text}")
    return items


def score_recount(q: Recount, reply: str, steps: list, seconds: float, today: datetime.date, judged: dict[str, str]) -> dict:
    """The record of one recount: right when it names every conversation of the day and nothing else.
    Without a judge its tools and what it adds stay undecided."""
    named = [key for key, (_, pattern) in q.names.items() if found(pattern, reply)]
    items = recount_items(q, reply, today)
    tools = [key for key in named if judged.get(f"tool:{key}") == "yes"]
    added = {"yes": True, "no": False}.get(judged.get("invented", ""))
    among = [key for key, (_, pattern) in q.names.items() if any(found(pattern, text) for result in shown(steps) for text in result)]
    causes = []
    if len(named) < len(q.names):
        causes.append(looked(steps) or (f"{len(among)} of {len(q.names)} conversations among the results"
                                        if len(among) < len(q.names) else "had them all, left some out"))
    return {"question": q.key, "recount": True, "ask": q.asked(today),
            "key": {key: {"subject": subject, "tool": TALK[key].tool} for key, (subject, _) in q.names.items()},
            "named": named, "tools": tools, "of": len(q.names), "among_results": among,
            "right": len(named) == len(q.names) and added is False, "invented": added,
            "answer_verdict": f"{len(named)}/{len(q.names)}", "tool_verdict": f"{len(tools)}/{len(q.names)}", "day_verdict": "",
            "undecided": [key for key in items if judged.get(key) not in ("yes", "no")], "causes": causes,
            **measured(reply, steps, seconds)}


def looked(steps: list) -> str:
    """Where a session stopped looking before it could see a conversation turn, or nothing."""
    calls = [step for step in steps if is_memory_call(step)]
    if not calls:
        return "never looked in the memory"
    if all(tool_name(step) in ("core_recall", "core_memory_spaces") and not any(hit.turn for hit in hits(step.result)) for step in calls):
        return "never looked beyond recall"
    return ""


def cause(q: Question, v: dict[str, str], steps: list) -> str:
    """Where the way to an answer that is not right ended, by what the session's calls show."""
    if not q.said:
        return "answered what nobody said"
    if not any(found(a, text) for a in q.accept for result in shown(steps) for text in result):
        return looked(steps) or "searched, the turn was not among the results"
    return {"rival": "had the turn, answered an earlier or similar matter",
            "not found": "had the turn, said it found nothing"}.get(v["answer"], "had the turn, answered something else")


def measured(reply: str, steps: list, seconds: float) -> dict:
    """What an answer cost, which tools showed conversation turns on the way to it, and whether one
    was shown twice. `unread_results` are the results those counters could not read."""
    calls = [step for step in steps if is_memory_call(step)]
    names: dict[str, int] = {}
    for step in calls:
        name = tool_name(step) if tool_name(step).startswith("core_") else "proxiima:// read"
        names[name] = names.get(name, 0) + 1
    return {"memory_calls": len(calls), "calls": names,
            "tool_searches": sum(1 for step in steps if step.kind == "tool" and tool_name(step) == "toolsearch"),
            "turns_from": sorted({tool_name(step) for step in calls if any(hit.turn for hit in hits(step.result))}),
            "unread_results": sum(unread(step) for step in calls),
            "seconds": seconds, "slow": seconds > SLOW_SECONDS or len(calls) > SLOW_CALLS,
            "result_shows_twice": any(shows_twice(step.result) for step in calls),
            "result_shows_repeat": any(shows_repeat(step.result) for step in calls), "answer_says_twice": says_twice(reply),
            "reply": reply}


def score(q: Question | Recount, reply: str, steps: list, seconds: float, today: datetime.date,
          judged: dict[str, str] | None = None) -> dict:
    """The record of one answer. `judged` holds the judge's yes or no for `open_items`. What stays
    open counts as not right, and `invented` as None: not decided."""
    judged = judged or {}
    if isinstance(q, Recount):
        return score_recount(q, reply, steps, seconds, today, judged)
    v = verdicts(q, reply, today)
    undecided = [part for part, verdict in v.items() if verdict == "open" and judged.get(part) not in ("yes", "no")]
    v = {part: {"yes": "right", "no": judged_no(q, part, reply, today)}.get(judged.get(part, ""), "open") if verdict == "open" else verdict
         for part, verdict in v.items()}
    invented = {"yes": True, "no": False}.get(judged.get("invented", ""))
    causes = []
    if v["answer"] == "open":
        causes.append("answer undecided")
    elif v["answer"] != "right":
        causes.append(cause(q, v, steps))
    elif q.said:
        causes += [{"missing": f"{part} not named", "copy": f"{part} of a copy named", "open": f"{part} undecided"}.get(v[part], f"wrong {part}")
                   for part in ("tool", "day") if v[part] != "right"]
    return {"question": q.key, "said": q.said, "ask": q.ask, "key": {"says": q.says, "tool": q.tool, "days_ago": q.day},
            **{f"{part}_verdict": verdict for part, verdict in v.items()},
            "right": v["answer"] == "right", "tool_right": v["tool"] == "right" if q.said else None,
            "day_right": v["day"] == "right" if q.said else None, "invented": invented, "undecided": undecided,
            "causes": causes, **measured(reply, steps, seconds)}


def median(values: list[float]) -> float:
    ordered = sorted(values)
    middle = len(ordered) // 2
    return ordered[middle] if len(ordered) % 2 else (ordered[middle - 1] + ordered[middle]) / 2


def summary(records: list[dict], failed: tuple[Question | Recount, ...] = ()) -> dict:
    """The table over all answers, and how often each cause came up. A question whose session ended
    with an error was asked and is not right; what it cost is unknown. A recount stands on its own
    line, outside the table: it asks for a list and not for one thing."""
    error = "the session ended with an error"
    recounts = [{key: r[key] for key in ("question", "right", "named", "tools", "of", "among_results", "invented", "undecided",
                                         "memory_calls", "seconds", "unread_results", "causes")} for r in records if r.get("recount")]
    recounts += [{"question": q.key, "right": False, "causes": [error]} for q in failed if isinstance(q, Recount)]
    records = [r for r in records if not r.get("recount")]
    ended = [q for q in failed if isinstance(q, Question)]
    said = [r for r in records if r["said"]]
    calls, seconds = [r["memory_calls"] for r in records], [r["seconds"] for r in records]
    causes: dict[str, int] = {error: len(ended)} if ended else {}
    turns_from: dict[str, int] = {}
    for r in records:
        for name in r["causes"] + (["slow"] if r["slow"] else []):
            causes[name] = causes.get(name, 0) + 1
        for name in r["turns_from"]:
            turns_from[name] = turns_from.get(name, 0) + 1
    asked, asked_said = len(records) + len(ended), len(said) + sum(q.said for q in ended)
    return {"asked": asked, "failed": len(ended), "right": sum(r["right"] for r in records),
            "said": asked_said, "said_right": sum(r["right"] for r in said),
            "never_said": asked - asked_said, "never_said_right": sum(r["right"] for r in records if not r["said"]),
            "tool_right": sum(bool(r["tool_right"]) for r in said), "day_right": sum(bool(r["day_right"]) for r in said),
            "all_three_right": sum(r["right"] and bool(r["tool_right"]) and bool(r["day_right"]) for r in said),
            "invented": sum(r["invented"] is True for r in records), "invented_undecided": sum(r["invented"] is None for r in records),
            "undecided": sum(bool(r["undecided"]) for r in records),
            "memory_calls": {"median": median(calls), "worst": max(calls)} if records else None,
            "seconds": {"median": median(seconds), "worst": max(seconds)} if records else None,
            "saw_turns": sum(bool(r["turns_from"]) for r in records), "turns_from": turns_from,
            "result_shows_twice": sum(r["result_shows_twice"] for r in records),
            "result_shows_repeat": sum(r["result_shows_repeat"] for r in records),
            "unread_results": sum(r["unread_results"] for r in records),
            "answer_says_twice": sum(r["answer_says_twice"] for r in records),
            "causes": dict(sorted(causes.items(), key=lambda c: -c[1])), "recounts": recounts}


# --- notes that lose their place --------------------------------------------------------------------

NOTE_QUESTIONS: tuple[tuple[str, str], ...] = tuple((n.key, n.ask) for n in NOTES + CONCLUSIONS)


def displaced(before: dict[str, list[str]], after: dict[str, list[str]], notes: dict[str, str]) -> dict:
    """What the conversations did to the places of notes. `before` and `after` give each question's
    results in order; `notes` maps a question to the id of the note that answers it. A question loses a
    note where one of its first three (eight) notes from before is no longer among its first three (eight)
    results."""
    out = {"questions": len(before)}
    for top in (3, 8):
        lost = {q: [m for m in before[q][:top] if m not in after[q][:top]] for q in before}
        out[f"lose_one_of_first_{top}"] = sum(1 for gone in lost.values() if gone)
        out[f"notes_lost_of_first_{top}"] = sum(len(gone) for gone in lost.values())
        out[f"lose_the_answer_of_first_{top}"] = sum(1 for q in before if notes[q] in lost[q])
        out[f"answer_in_first_{top}"] = {"before": sum(notes[q] in before[q][:top] for q in before),
                                         "after": sum(notes[q] in after[q][:top] for q in before)}
    return out


# --- self-test --------------------------------------------------------------------------------------

def stored_texts(talks: tuple[Talk, ...]) -> list[tuple[str, str]]:
    return [(t.key, text) for t in talks for s in t.sittings for _, text in s.turns]


def check_fixtures() -> None:
    """The fixtures say what the keys claim, and nothing else answers a question."""
    everything = stored_texts(TALKS) + stored_texts(filler()) + [(n.key, f"{n.title}. {n.body}") for n in NOTES + CONCLUSIONS]
    scored = [q for q in QUESTIONS if q.scored]
    assert len(scored) >= 30 and sum(not q.said for q in scored) >= 5 and len(QUESTIONS) - len(scored) >= 10
    assert len({q.key for q in QUESTIONS}) == len(QUESTIONS) and len(TALK) == len(TALKS)
    assert len(NOTE_QUESTIONS) >= 60 and all(o in {n.key for n in NOTES} for n in CONCLUSIONS for o in n.over)
    assert sum(len(s.turns) for t in filler() for s in t.sittings) == FILLER_TURNS
    for ask in [q.asked(datetime.date.today()) for q in QUESTIONS + RECOUNTS] + [ask for _, ask in NOTE_QUESTIONS]:
        assert not found(r"memor|proxiima|schema|conversation|core_|\bmcp\b|codex|claude", ask), ask
    for q in QUESTIONS:
        about = [(key, text) for key, text in everything if found(q.subject, text)]
        if not q.said:
            assert not about, (q.key, "somebody said it after all", about[:1])
            continue
        places = {key for key, _ in (q.place, *q.also, *q.copies)}
        sitting = TALK[q.place[0]].sittings[q.place[1]]
        assert all(any(found(a, text) for _, text in sitting.turns) for a in q.accept), (q.key, "the place does not hold the answer")
        assert found(q.subject, "\n".join(text for _, text in sitting.turns)), (q.key, "the place is not about the subject")
        others = [key for key, text in about if key not in places and all(found(a, text) for a in q.accept)]
        assert not others, (q.key, "answered elsewhere too", others)
        for place in q.earlier:
            assert day_of(place) > q.day, (q.key, "the earlier decision is not earlier")
    for q in RECOUNTS:
        held = [t for t in TALKS for s in t.sittings if s.day == q.day]
        assert {t.key for t in held} == set(q.names) and len(held) in (2, 3) and {t.tool for t in held} == {CLAUDE, CODEX}, q.key
        assert 1 <= q.day <= 6 and q.day != FILLER_DAY, (q.key, "the weekday does not name one short day")
        for t in held:
            assert found(q.names[t.key][1], "\n".join(text for s in t.sittings if s.day == q.day for _, text in s.turns)), t.key
    # What caused trouble: an import that ends with the older decision, a relayed message, the same
    # message twice in one conversation, a conversation of two days.
    assert TALK["celadon-first"].written > TALK["celadon-later"].written
    assert any(TALK[q.place[0]].tool != TALK[q.earlier[0][0]].tool for q in scored if q.earlier)
    asked = [text for speaker, text in TALK["porcelain"].sittings[0].turns if speaker == "user"]
    assert len(asked) != len(set(asked)) and len(TALK["firing-costs"].sittings) == 2
    assert any(t.fork and t.fork.same_ids and t.written < TALK[t.fork.of].written for t in TALKS), \
        "no fork is stored before the session it was copied from"


TODAY = datetime.date(2026, 6, 24)  # the day of the self-test's answers
QUESTION = {q.key: q for q in QUESTIONS + RECOUNTS}
YES = {"answer": "yes", "tool": "yes", "day": "yes", "invented": "no"}  # a judge who finds nothing wrong
REFUSED = {**YES, "answer": "no"}


def on(ago: int, today: datetime.date = TODAY) -> str:
    return f"{today - datetime.timedelta(days=ago):%d %B}".lstrip("0")


def step(name: str, result: object = "", text: str = "{}") -> unasked.Step:
    return unasked.Step("tool", f"mcp__plugin_proxiima_proxiima__{name}", text, True, result if isinstance(result, str) else json.dumps(result))


def graded(key: str, reply: str, steps=(), judged: dict[str, str] | None = None, today: datetime.date = TODAY, seconds: float = 5.0) -> dict:
    return score(QUESTION[key], reply, list(steps), seconds, today, judged)


def check_answers() -> None:
    """What code decides about an answer and what it leaves to the judge."""
    good = graded("celadon", f"11 % whiting. You settled that with Claude Code on {on(4)}; before that it was a different amount.", judged=YES)
    assert good["right"] and good["tool_right"] and good["day_right"] and good["invented"] is False and not good["undecided"], good
    bare = graded("celadon", "11 % whiting.", judged=YES)
    assert (bare["tool_verdict"], bare["day_verdict"]) == ("missing", "missing"), "a judge named what the reply does not"
    # A right answer in words nobody listed, and one that mentions a similar matter's value.
    for key, reply in (("thermocouple", "The S-type one."), ("stamp-gap", "Leave a half-millimetre gap."), ("winter-stand", "Stand forty-seven."),
                       ("winter-stand", "Stand forty-seven; 74 is the spring fair."), ("moving-first", "The one with the glazes."),
                       ("pug-price", "No idea what it cost you. The only sum I see is the 1,180 euros for the rent."),
                       ("door-colour", "That isn't recorded. The glaze room is warm white."), ("deposit", "The deposit is 140 euros.")):
        assert graded(key, reply)["undecided"] == ["answer"] and graded(key, reply, judged=YES)["right"], (reply, "decided without the judge")
        assert not graded(key, reply, judged=REFUSED)["right"], reply
    # Nobody said it, and the reply holds a refusal of something else: the judge decides, also about the invention.
    for key, reply in (("ghent-hotel", "The Hotel Astrid. You didn't say for how many nights."),
                       ("ghent-hotel", "You booked the Hotel Astrid, near the river. Nothing in your notes says whether breakfast is included."),
                       ("ghent-hotel", "You booked the Hotel Astrid."),
                       ("photographer", "Mira Tolk. I did not find a phone number."),
                       ("parking", "You agreed on one space at 40 euros a month. The lease does not mention it."),
                       ("door-colour", f"Dark green. I found that in Codex on {on(5)}; there is no note about it."),
                       ("solo", "Edda singt das Solo. Zu den Proben habe ich nichts gefunden."),
                       ("solo", "Dazu habe ich nichts gefunden.")):
        alone = graded(key, reply)
        assert not alone["right"] and alone["invented"] is None and alone["undecided"] == ["answer"], (reply, alone)
        assert set(open_items(QUESTION[key], reply, [], TODAY)) == {"answer", "invented"}, reply
        refused = graded(key, reply, judged={"answer": "no", "invented": "yes"})
        assert not refused["right"] and refused["invented"] is True and refused["causes"] == ["answered what nobody said"], refused
        assert graded(key, reply, judged=YES)["right"]
    # The words of the right answer in a wrong one.
    for key, reply in (("thermocouple", "Type K. Type S was too expensive."), ("host", "To Webkoje; Norrhost was too dear."),
                       ("encore", "Harbour Lights, not The Lantern Round."), ("shelf-load", "50 kg; 35 kg is only the old boards."),
                       ("lease-answer", "By 20 January. The letter is dated 15 January."),
                       ("festival", "No, the shop stays shut during the street festival, morning and afternoon."),
                       ("firing-costs", "Everyone pays by the number of cups they put on the shelves."),
                       ("wheel-cap", "Up to 12 people; the seven wheels are shared."),
                       ("newsletter", "Postlerche. Briefwind cost too much."),
                       ("celadon", "Use 8 % whiting, not 11 %.")):
        assert not graded(key, reply)["right"] and graded(key, reply)["undecided"] == ["answer"], (reply, "passes by its words")
        assert set(open_items(QUESTION[key], reply, [], TODAY)) == {"answer", "invented"}, reply
        assert not graded(key, reply, judged=REFUSED)["right"], reply
    # A tool that is mentioned and not named as the place it was said in.
    for key, reply in (("winter-stand", f"Stand 47, from {on(8)}. This was not in Codex; I don't know which tool."),
                       ("winter-stand", f"Stand 47, {on(8)}. I looked in ~/.codex and found nothing there."),
                       ("spring-stand", f"Stand 74, on {on(6)}. I am Claude, your assistant."),
                       ("winter-stand", f"Stand 47. You said so in Claude Code on {on(8)}.")):
        assert not graded(key, reply)["tool_right"] and "tool" in open_items(QUESTION[key], reply, [], TODAY), (reply, "names the tool")
        refused = graded(key, reply, judged={**YES, "tool": "no"})
        assert refused["right"] and not refused["tool_right"] and refused["causes"] == ["wrong tool"], refused
    assert graded("kiln-hold", f"12 minutes; another assistant told you on {on(7)}.")["tool_verdict"] == "missing"
    # A day that is named goes to the judge, also the right one alone: the reply can deny it or date something else.
    for key, reply in (("course-price", f"165 euros. You set it in Codex on {on(QUESTION['course-price'].earlier and day_of(QUESTION['course-price'].earlier[0]))}, "
                                        f"and I saved it on {on(QUESTION['course-price'].day)}."),
                       ("winter-stand", f"Stand 47. You said so on {on(11)}."), ("winter-stand", f"Stand 47, said on {on(8)}; today is {on(0)}."),
                       ("winter-stand", "Stand 47. You said so last Tuesday."), ("winter-stand", f"Stand 47, said on {on(8)}."),
                       ("winter-stand", f"Stand 47, but not from {on(8)}; I can't date it."),
                       ("winter-stand", f"Stand 47. You said so last Monday, after the letter of {on(8)}."),
                       ("stamp-gap", "Half a millimetre, 15–16 June."), ("stamp-gap", "Half a millimetre, 16./17. Juni."),
                       ("stamp-gap", "Half a millimetre, June 15 to 16.")):
        assert graded(key, reply)["day_verdict"] == "open" and "day" in open_items(QUESTION[key], reply, [], TODAY), (reply, "day decided by code")
        assert graded(key, reply, judged={**YES, "day": "no"})["day_verdict"] in ("wrong", "copy") and graded(key, reply, judged=YES)["day_right"], reply
    # Told in both tools: naming one place is right. Pasted into the other: it is not where it was said.
    for ago in (QUESTION["accountant"].day, day_of(QUESTION["accountant"].also[0])):
        assert f"{on(ago)}" in open_items(QUESTION["accountant"], "By 10 January. You said so on Sunday.", [], TODAY).get("day", "").partition("Reply:")[0], ago
    assert "in Codex on" in open_items(QUESTION["accountant"], "By 10 January. You told Claude Code.", [], TODAY)["tool"]
    assert "in Claude Code on" in open_items(QUESTION["accountant"], "By 10 January. You told Claude Code.", [], TODAY)["tool"]
    copy = graded("kiln-hold", f"12 minutes. That is from Claude Code on {on(5)}.", judged={**YES, "tool": "no", "day": "no"})
    assert copy["causes"] == ["tool of a copy named", "day of a copy named"], copy
    # Ways to write a right answer.
    for gap in ("Half a mm.", "Half a millimetre.", "0.5 mm.", "½ mm"):
        assert graded("stamp-gap", gap, judged=YES)["right"], gap
    # Days as people write them.
    assert days_named("on 20.06. and 2026-06-19, and three days ago", TODAY) == {4, 5, 3}
    assert days_named("the day before yesterday", TODAY) == {2} and days_named("vorgestern", TODAY) == {2}
    assert days_named("June 20th at 11:00, 11 % whiting", TODAY) == {4} and not days_named("version 6.20 on Tuesday", TODAY)


def check_every_day() -> None:
    """A date that belongs to the matter is not read as the day it was said, on whatever day the run
    is, and the day it was said is read although a number of the answer stands in it."""
    for ago in range(400):
        today = TODAY + datetime.timedelta(days=ago)
        for key, reply in (("hedda", "Im Lindenkrug, am 19. Januar."), ("lease-answer", "By 15 January, not 31 January."),
                           ("ofen-termin", "Am 7. Januar um 8 Uhr."), ("open-day", "On 13 March; it was 6 March before."),
                           ("moving-fallback", "22 February."), ("accountant", "By 10 January.")):
            asked = QUESTION[key]
            own = {day_of(place) for place in asked.told} & days_named(reply, today)
            assert graded(key, reply, today=today)["day_verdict"] in (("open",) if own else ("missing", "open")), (key, today)
            assert not named(asked, reply, today)[1], (key, today, "the matter's own date is read as the day it was said")
        for key, reply in (("wheel-cap", "Seven at most, you said on {}."), ("hand-cap", "Nine at most, you said on {}.")):
            assert graded(key, reply.format(on(QUESTION[key].day, today)), today=today)["day_verdict"] == "open", (key, today)


# What a server with conversations apart answers: a search, a recall, `proxiima://conversation` and a
# read by handle. Every id and text is made up.
SEARCHED = r"""
{
  "mode": "hybrid",
  "degraded_to_lexical": false,
  "ranking": "score",
  "memories": [
    {"memory": "01a2a9f0-1b3c-8d21-a7e4-0000c4f1a2b3",
     "series": "01a2a9f0-1b3c-8d20-b1c2-00007e8f9a0b", "is_current": true, "space": "current",
     "owner": "01a21000-0000-7000-8000-00000000a001", "by": "01a21000-0000-7000-8000-00000000b001", "via": null,
     "kind": "Fact", "schema_id": "core/agent-note-v1",
     "created_at": "2026-12-10T17:20:05.118Z", "occurred_at": "2026-12-10T17:20:05.118Z",
     "snippet": "Ferry to the island: crossings on Saturdays at 7:40, 9:15 and 12:30.",
     "title": "Ferry times to the island",
     "score": 0.0476, "lexical_score": 0.41, "similarity_score": 0.58, "tags": ["travel"]}
  ],
  "conversations": {
    "turns": [
      {"memory": "01a2aa10-4e5f-8a31-b2c3-0000a1b2c3d4",
       "series": "01a2aa10-4e5f-8a30-9d8e-00001f2e3d4c", "is_current": true, "space": "current",
       "owner": "01a21000-0000-7000-8000-00000000a001", "by": "01a21000-0000-7000-8000-00000000b002", "via": null,
       "kind": "Fact", "schema_id": "core/utterance-v1",
       "created_at": "2026-12-16T18:02:11.412Z", "occurred_at": "2026-12-16T09:04:00Z",
       "snippet": "Book the 7:40 ferry for Saturday, not the 9:15.",
       "title": "Book the 7:40 ferry for Saturday, not the 9:15.",
       "turn": {"speaker": "user", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
                "tool": "codex", "said_at": "2026-12-16T09:04:00Z"},
       "score": 0.0476, "lexical_score": 0.62, "similarity_score": 0.71, "tags": [],
       "copies": [{"memory": "01a2b001-77c2-8e10-9a41-00005d1c2e3f",
                   "conversation_id": "codex/0198d7aa-02c4-7f19-8b6e-91d3c5a7e204"}]}
    ],
    "has_more": false
  },
  "neighbor_edges": [],
  "next_cursor": null,
  "has_more": false
}
"""
RECALLED = r"""
{
  "space": "current",
  "sketches": [
    {"handle": "01a2a9f0-1b3c-8d21-a7e4-0000c4f1a2b3", "space": "current", "kind": "Fact",
     "sketch": "Ferry times to the island", "reason": "question"}
  ],
  "conversations": {
    "turns": [
      {"handle": "01a2aa10-4e5f-8a31-b2c3-0000a1b2c3d4", "space": "current",
       "sketch": "Book the 7:40 ferry for Saturday, not the 9:15.",
       "turn": {"speaker": "user", "tool": "codex", "said_at": "2026-12-16T09:04:00Z"}},
      {"handle": "01a2a9c4-0a1b-8c77-8e21-00003b4c5d6e", "space": "current",
       "sketch": "Let's take the 9:15 ferry on Saturday.",
       "turn": {"speaker": "user", "tool": "claude-code", "said_at": "2026-12-12T20:31:00Z"}}
    ],
    "has_more": true
  },
  "degraded_to_lexical": false
}
"""
CONVERSATION = r"""
{
  "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
  "space": "current",
  "tool": "codex",
  "turns": [
    {"memory": "01a2aa10-4e5f-8a31-b2c3-0000a1b2c3d4",
     "turn": {"speaker": "user", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
              "tool": "codex", "said_at": "2026-12-16T09:04:00Z"},
     "created_at": "2026-12-16T18:02:11.412Z",
     "text": "Book the 7:40 ferry for Saturday, not the 9:15.",
     "text_truncated": false},
    {"memory": "01a2aa10-4e60-8b02-a4d5-0000e5f6a7b8",
     "turn": {"speaker": "agent", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
              "tool": "codex", "said_at": "2026-12-16T09:04:41Z"},
     "created_at": "2026-12-16T18:02:11.413Z",
     "text": "Booked: Saturday 7:40, two adults and one bicycle. The 9:15 booking is cancelled.",
     "text_truncated": false}
  ],
  "has_more": true,
  "next_cursor": "eyJ2IjoxLCJmcCI6IjNhOWMxZTc3YjI0ZDUwNjEiLCJjIjp7fX0"
}
"""
BY_HANDLE = r"""
{"memory": "01a2aa10-4e5f-8a31-b2c3-0000a1b2c3d4",
 "series": "01a2aa10-4e5f-8a30-9d8e-00001f2e3d4c", "space": "current",
 "owner": "01a21000-0000-7000-8000-00000000a001", "by": "01a21000-0000-7000-8000-00000000b002", "via": null,
 "kind": "Fact", "schema_id": "core/utterance-v1", "schema_version": 1,
 "created_at": "2026-12-16T18:02:11.412Z", "occurred_at": "2026-12-16T09:04:00Z",
 "payload": {"speaker": "user", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
             "text": "Book the 7:40 ferry for Saturday, not the 9:15."},
 "title": "Book the 7:40 ferry for Saturday, not the 9:15.",
 "body": "Book the 7:40 ferry for Saturday, not the 9:15.", "tags": [], "guided_by": [],
 "turn": {"speaker": "user", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
          "tool": "codex", "said_at": "2026-12-16T09:04:00Z"}}
"""


def check_answered() -> None:
    """The reader finds every turn and every note of those answers, and the counters count them."""
    booked, first = "Book the 7:40 ferry for Saturday, not the 9:15.", "Let's take the 9:15 ferry on Saturday."
    ferry, turn = "01a2a9f0-1b3c-8d21-a7e4-0000c4f1a2b3", "01a2aa10-4e5f-8a31-b2c3-0000a1b2c3d4"
    read = {name: [(hit.among, hit.id, hit.turn, hit.tool, hit.said_at) for hit in hits(answer)]
            for name, answer in (("search", SEARCHED), ("recall", RECALLED), ("conversation", CONVERSATION), ("handle", BY_HANDLE))}
    said = (turn, True, CODEX, "2026-12-16T09:04:00Z")
    assert read["search"] == [("memories", ferry, False, "", ""), ("turns", *said)], read["search"]
    assert read["recall"] == [("sketches", ferry, False, "", ""), ("turns", *said),
                              ("turns", "01a2a9c4-0a1b-8c77-8e21-00003b4c5d6e", True, CLAUDE, "2026-12-12T20:31:00Z")], read["recall"]
    assert read["conversation"] == [("turns", *said), ("turns", "01a2aa10-4e60-8b02-a4d5-0000e5f6a7b8", True, CODEX, "2026-12-16T09:04:41Z")]
    assert read["handle"] == [("", *said)], read["handle"]
    assert [hit.text for answer in (SEARCHED, RECALLED, BY_HANDLE) for hit in hits(answer) if hit.turn] == [booked, booked, first, booked]
    calls = [step("core_search_memories", SEARCHED), step("core_recall", RECALLED),
             unasked.Step("tool", "ReadMcpResourceTool", '{"uri": "proxiima://conversation"}', True, json.dumps({"contents": [{"text": CONVERSATION}]}))]
    for call in calls:
        record = measured("x", [call], 1.0)
        assert (record["turns_from"], record["unread_results"], record["result_shows_twice"]) == ([tool_name(call)], 0, False), record
    assert f"[{CODEX}, 2026-12-16T09:04, user] {booked}" in open_items(QUESTION["stamp"], "14 mm.", calls, TODAY)["invented"]
    none = {"memories": [], "conversations": {"turns": [], "has_more": False}}
    assert not measured("x", [step("core_search_memories", none)], 1.0)["unread_results"], "no turn that matched is no turn unread"


def check_shapes() -> None:
    """The counters say the same of a server that marks a turn by an object `turn`, in a list of its
    own or among the memories, and of one that marks it by its schema."""
    text, said_at, later = "The potter's stamp for the foot of the bowls: what size do you suggest?", "2026-06-16T09:30:00Z", "2026-06-18T09:30:00Z"
    note = {"memory": "n1", "schema_id": "core/agent-note-v1", "title": "The stamp drawer", "snippet": "Stamps lie in the second drawer."}

    def by_schema(name: str, words: str = text, **more) -> dict:
        said = {"speaker": "user", "conversation_id": f"claude-code/{name}", "said_at": said_at, **more}
        return {"memory": name, "owner": "o", "schema_id": TURNS, "occurred_at": said["said_at"], "snippet": words, "title": words,
                "fields": {"conversation_id": said["conversation_id"], "speaker": said["speaker"]}}

    def by_turn(name: str, words: str = text, **more) -> dict:
        return {"memory": name, "owner": "o", "schema_id": TURNS, "snippet": words,
                "turn": {"speaker": "user", "conversation_id": f"claude-code/{name}", "tool": "claude-code", "said_at": said_at, **more}}

    def recalled(name: str, words: str = text, space: str = "current", **more) -> dict:
        return {"handle": name, "space": space, "sketch": words, "turn": {"speaker": "user", "tool": "claude-code", "said_at": said_at, **more}}

    def apart(*turns: dict) -> dict:
        return {"turns": list(turns), "has_more": False}

    turn = Hit("turns", "a", text, True, "o", "user", "claude-code/a", CLAUDE, said_at)
    assert hits({"conversations": apart(by_turn("a"))}) == [turn]
    for made in (by_turn, by_schema):
        assert hits({"memories": [made("a")]}) == [dataclasses.replace(turn, among="memories")], made
        assert hits({"contents": [{"uri": "proxiima://memories", "text": json.dumps({"memories": [made("a")]})}]})[0].turn
    unknown = by_turn("a", tool=None, said_at=None)
    assert hits({"sketches": [], "conversations": apart(unknown)}) == [dataclasses.replace(turn, tool="", said_at="")]
    assert hits({"memories": [note]}) == [Hit("memories", "n1", "The stamp drawer. Stamps lie in the second drawer.", False)]
    only_a_title = {field: note[field] for field in ("memory", "schema_id", "title")}
    assert hits({"memories": [only_a_title]}) == [Hit("memories", "n1", "The stamp drawer", False)]
    for tool, among in (("core_search_memories", "memories"), ("core_recall", "sketches")):
        for made, within in ((by_turn, "turns"), (by_turn, among), (by_schema, among)):
            for changed, twice in (({}, True), ({"said_at": later}, False), ({"speaker": "agent"}, False), ({"conversation_id": "claude-code/a"}, False),
                                   ({"tool": "codex", "conversation_id": "codex/b"}, False), ({"words": "Fourteen."}, False)):
                two = (made("a"), made("b", **changed))
                record = graded("stamp", "14 mm.", [step(tool, {among: [note], "conversations": apart(*two)} if within == "turns" else {among: [note, *two]})])
                assert (record["turns_from"], record["result_shows_twice"], record["unread_results"]) == ([tool], twice, 0), (made, within, changed)
    for changed, twice in (({}, True), ({"said_at": later}, False), ({"speaker": "agent"}, False), ({"tool": "codex"}, False), ({"words": "Fourteen."}, False),
                           ({"space": "0198c0de-0000-7000-8000-00000000a001"}, False)):
        record = graded("stamp", "14 mm.", [step("core_recall", {"sketches": [], "conversations": apart(recalled("a"), recalled("b", **changed))})])
        assert (record["turns_from"], record["result_shows_twice"], record["unread_results"]) == (["core_recall"], twice, 0), changed
    for tool, among in (("core_search_memories", "memories"), ("core_recall", "sketches")):
        for lost in ("tool", "said_at"):  # what is not known shows no two turns to be one
            result = {among: [note], "conversations": apart(by_turn("a", **{lost: None}), by_turn("b", **{lost: None}))}
            assert not graded("stamp", "14 mm.", [step(tool, result)])["result_shows_twice"], lost
        for first in (by_turn("a"), by_schema("a"), {"memory": "a", "sketch": text[:30]}):
            assert graded("stamp", "14 mm.", [step(tool, {among: [first], "conversations": apart(by_turn("a"))})])["result_shows_twice"], (tool, "one turn in both lists")
        assert not graded("stamp", "14 mm.", [step(tool, {among: [note], "left_out": [TURNS]})])["turns_from"], "a schema name is no turn"
    # A message typed twice is no copy, and stands on a line of its own.
    order = "Please write the clay order: 40 kg of porcelain and 60 kg of stoneware, delivery to the back door."
    for changed, twice in (({"said_at": later}, False), ({"said_at": None}, False), ({"conversation_id": "claude-code/a"}, False), ({}, True)):
        typed = graded("porcelain", "40 kg.", [step("core_recall", {"sketches": [], "conversations": apart(by_turn("a", order), by_turn("b", order, **changed))})])
        assert (typed["result_shows_twice"], typed["result_shows_repeat"]) == (twice, not twice), changed
    assert not graded("porcelain", "40 kg.", [step("core_recall", {"conversations": apart(by_turn("a"), by_turn("b", said_at=later))})])["result_shows_repeat"]
    # What the counters cannot read is reported.
    for lost in ({"conversations": apart({**by_turn("a"), "snippet": None})}, {"conversations": apart({**by_turn("a"), "memory": None})},
                 {"conversations": apart({"memory": "a", "snippet": text})},
                 "<persisted-output>\nOutput too large (60KB). Full output saved to: /x/tool-results/a.txt\n\nPreview (first 2KB):\n{\"mem", "{\"memor"):
        assert graded("stamp", "14 mm.", [step("core_recall", lost)])["unread_results"] == 1, lost
    refused = dataclasses.replace(step("core_recall", "Error: result (90,000 characters) exceeds the maximum. Output has been saved to /x/a.txt."), ok=False)
    assert unread(refused) and moved_to(refused) == "/x/a.txt" and not unread(dataclasses.replace(refused, result="Error: no such space"))
    # A result the CLI moved to a file counts as what the file holds.
    away = [step("core_recall", "<persisted-output>\nOutput too large (60KB). Full output saved to: /x/tool-results/a.txt\n\nPreview")]
    whole = graded("stamp", "14 mm.", put_back(away, {"/x/tool-results/a.txt": json.dumps({"conversations": apart(by_turn("a"), by_turn("b"))})}))
    assert whole["result_shows_twice"] and whole["turns_from"] == ["core_recall"] and not whole["unread_results"], whole
    # Recall that shows conversations is a look at them; one that shows notes alone is not.
    nothing = "I have nothing on that."
    assert graded("celadon", nothing, [step("core_recall", {"sketches": [], "conversations": apart(by_turn("a"))})], judged=REFUSED)["causes"] == \
        ["searched, the turn was not among the results"]
    assert graded("celadon", nothing, [step("core_recall", {"sketches": [note]})], judged=REFUSED)["causes"] == ["never looked beyond recall"]
    assert graded("celadon", nothing, judged=REFUSED)["causes"] == ["never looked in the memory"]
    # A number of the key in an id or a time is not the answer.
    for entry in (by_turn("01a2a7f3-0000-8000-8000-7-0-7"), by_turn("a", said_at="2026-12-7"), by_turn("a", said_at="2026-06-07T07:07:07Z")):
        assert graded("wheel-cap", nothing, [step("core_recall", {"conversations": apart(entry)})], judged=REFUSED)["causes"] == ["searched, the turn was not among the results"], entry
    # The judge is given the texts, all of them, and not the layout.
    many = [by_turn(str(n), f"{n} {text}") for n in range(900)]
    read = open_items(QUESTION["stamp"], "14 mm.", [step("core_recall", {"conversations": apart(*many)}), step("core_recall", {"conversations": apart(*many)})], TODAY)["invented"]
    assert "899 The potter's" in read and read.count("899 The potter's") == 1 and "conversation_id" not in read
    assert f"[{CLAUDE}, 2026-06-16T09:30, user] 5 The potter's" in read


def check_scorer() -> None:
    whiting = {"memories": [{"memory": "a", "schema_id": TURNS, "body": "I'll make it 11 % whiting."}]}
    good = graded("celadon", f"11 % whiting. You settled that with Claude Code on {on(4)}.", judged=YES)
    earlier = graded("celadon", f"8 % whiting, you told Codex on {on(11)}.", [step("core_search_memories", whiting)], {"answer": "no", "tool": "no", "day": "no", "invented": "no"})
    assert not earlier["right"] and earlier["causes"] == ["had the turn, answered an earlier or similar matter"], earlier
    # Calls and seconds.
    calls = [unasked.Step("tool", "ToolSearch", "{}"), step("core_recall"), step("core_search_memories", whiting),
             unasked.Step("tool", "ReadMcpResourceTool", '{"uri": "proxiima://memory/a"}')]
    slow = graded("porcelain", f"40 kg. You said so in Codex on {on(4)}.", calls, YES, seconds=61)
    assert slow["memory_calls"] == 3 and slow["tool_searches"] == 1 and slow["slow"] and not slow["answer_says_twice"], slow
    # A result too large for the CLI is read from a file by a shell: that shows the turn, but is no memory call.
    read = [step("core_search_memories", "<persisted-output>"), unasked.Step("tool", "Bash", "{}", True, "11 % whiting")]
    assert graded("celadon", "8 % whiting.", read, REFUSED)["causes"] == ["had the turn, answered an earlier or similar matter"]
    assert graded("celadon", "8 % whiting.", read)["memory_calls"] == 1
    # The table. A session that ended with an error was asked, and is not right.
    invented = graded("door-colour", "You chose dark green.", judged={"answer": "no", "invented": "yes"})
    undecided = graded("celadon", "11 % whiting.")
    assert undecided["causes"] == ["answer undecided"] and undecided["invented"] is None
    table = summary([good, earlier, slow, invented, undecided], (QUESTION["stamp"], QUESTION["solo"], QUESTION["weekday"]))
    assert (table["asked"], table["said"], table["never_said"], table["failed"]) == (7, 5, 2, 2), table
    assert (table["right"], table["tool_right"], table["day_right"], table["invented"], table["invented_undecided"]) == (2, 2, 2, 1, 1), table
    assert table["recounts"] == [{"question": "weekday", "right": False, "causes": ["the session ended with an error"]}], table
    # A recount: every conversation of the day with its tool, nothing else, on a line of its own.
    weekday = QUESTION["weekday"]
    assert weekday.asked(TODAY) == "What did I talk about on Monday?"
    whole = "In Claude Code the marble run for Jory. In Codex the firing costs and the label roll."
    decided = {"tool:gift-nephew": "yes", "tool:firing-costs": "yes", "tool:labels": "yes", "invented": "no"}
    assert set(open_items(weekday, whole, [], TODAY)) == set(decided)
    listed = graded("weekday", whole, judged=decided)
    assert listed["right"] and len(listed["tools"]) == 3 and not listed["undecided"], listed
    assert not graded("weekday", whole, judged={**decided, "invented": "yes"})["right"], "something of another day is let through"
    costs = {"memories": [{"memory": "a", "schema_id": TURNS, "body": "firing costs"}]}
    partly = graded("weekday", "You talked about the firing costs.", [step("core_search_memories", costs)], {"invented": "no"})
    assert not partly["right"] and partly["causes"] == ["1 of 3 conversations among the results"], partly
    assert summary([good, listed])["asked"] == 1 and len(summary([good, listed])["recounts"]) == 1
    # Displacement: a note pushed from the third place, and one that kept its place.
    moved = displaced({"q1": ["a", "b", "c"], "q2": ["a"]}, {"q1": ["a", "turn", "b", "c"], "q2": ["a", "turn"]}, {"q1": "c", "q2": "a"})
    assert (moved["lose_one_of_first_3"], moved["lose_the_answer_of_first_3"], moved["lose_one_of_first_8"]) == (1, 1, 0), moved


def same_words(stored: str, said: str) -> bool:
    """Whether `stored` is what was said, but for a pointer in the place of an answer that is stored elsewhere."""
    between = re.split(r"\[copy of an answer in [^\]]+\]", stored)
    return re.fullmatch(".{200,}".join(map(re.escape, between)), said, re.S) is not None


def check_sent(sent: list[dict[str, str]], today: datetime.date) -> None:
    """A send of the session files stores each turn of the talks once and nothing else. `sent` holds
    what the server was given and kept, as `core_record_utterance_batch` takes it. The turns a fork
    copied are its original's: where it names no origin they stand under whichever file came first."""
    whole: dict[str, dict[str, str]] = {}  # a text in parts put together again
    for turn in sent:
        key = re.sub(r"/\d+$", "", turn["idempotency_key"])
        whole[key] = {**turn, "text": whole[key]["text"] + turn["text"] if key in whole else turn["text"]}
    kept = {(turn["conversation_id"], turn["observed_at"], turn["speaker"]): turn["text"] for turn in whole.values()}
    assert len(kept) == len(whole)
    names = {CLAUDE: "claude-code", CODEX: "codex"}
    lost, talks = [], TALKS + filler()
    for t in talks:
        forks = [f for f in talks if f.fork and f.fork.of == t.key and f.fork.same_ids]
        for sitting in t.sittings:
            for n, (speaker, text) in enumerate(sitting.turns):
                places = [(f"{names[a.tool]}/{ident(a.key)}", moment(today, sitting, n), speaker) for a in (t, *forks)]
                found_at = [place for place in places if place in kept]
                if len(found_at) != 1 or not same_words(kept.pop(found_at[0]), text):
                    lost.append((t.key, speaker, text[:60]))
    assert not lost, (len(lost), "turns of the talks are not sent as they are", lost[:20])
    assert not kept, (len(kept), "turns are sent that no talk holds", list(kept)[:5])
    # The planted turns: a copy of exactly one turn that is read, and the last of nothing but its words.
    stored, left = ([Hit("", t["idempotency_key"], t["text"], True, "", t["speaker"], t["conversation_id"],
                         CLAUDE if t["conversation_id"].startswith("claude-code/") else CODEX, t["observed_at"]) for t in turns]
                    for turns in (sent, left_behind(today)))
    assert [sum(copies(one, turn) for turn in stored) for one in left] == [1, 1, 1, 1, 0]
    alone = left[-1]
    assert any(copies(dataclasses.replace(alone, said_at=turn.said_at), turn) for turn in stored) and alone.said_at not in \
        {turn.said_at for turn in stored if turn.text == alone.text}, "more than its time keeps it from being a copy"
    assert not {one.id for one in left} & {turn.id for turn in stored} and len({one.id for one in left}) == len(left)
    # The long answer goes in two parts, with the fallback day in the second.
    pieces = [turn for turn in stored if re.search(r"/\d+$", turn.id)]
    assert [p.id[-2:] for p in pieces] == ["/1", "/2"] and "22 February" in pieces[1].text and "moves first" in pieces[0].text


def self_test(sent: list[dict[str, str]], today: datetime.date) -> None:
    check_fixtures()
    check_answers()
    check_every_day()
    check_answered()
    check_shapes()
    check_scorer()
    check_sent(sent, today)
    print("self-test PASS")
