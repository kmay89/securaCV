#!/usr/bin/env python3
"""Hold the canary's event egress to what its backfill test assumes.

The SD event log's reconnect backfill (backlog F37) keeps its rules in the
pure `firmware/common/csi/src/csi_event_backfill.h`, and
`firmware/tests_host/test_csi_event_backfill.cpp` replays whole outages
against it. That test runs the planner inside a model world, and two of the
properties it asserts are properties of the model, not of the planner
(rules 1-3 below; the model also supplies three glue values, rules 4-6).
`firmware/tests_host/test_canary_event_egress.cpp` (backlog F103, F104)
compiles the egress itself, so its RAM hold and card wait are held by
behavior; it still models `securacv_mqtt.cpp` and `main.cpp`, which this
check holds. The two model properties:

- the model's live publish refuses while the MQTT offline queue still holds
  records, and
- the model's host publishes the tamper-topic bridge before it commits the
  row.

In the firmware those are `mqtt_publish_event_live()` in
`firmware/canary/lib/securacv_mqtt/src/securacv_mqtt.cpp` and
`csi_event_egress_pump()` in `firmware/canary/src/csi_event_egress.cpp`.
Reviewing F37, someone deleted the refusal and gated the bridge on the
backlog, and every host test and lint stayed green. This check is the guard
those two edits lacked. The re-review then got past its first rule set with
a bridge gated on `s_replay_run`, an `if (false)` decoy in front of a bridge
moved after the commit, a zero id floor in `current_link()` or `begin()`,
and a deleted epoch bump or `not_owed()` call; rules 3-6 refuse those.

## The rules

1. `mqtt_publish_event_live()` refuses while the offline queue holds
   records. Before its publish there is an `if (...) return false;` whose
   condition is a plain `||` chain with `!s_offline_q.empty()` as one term.
   Without that refusal, a backfilled row (its id above the watermark) goes
   out ahead of queued `events` rows with lower ids, and Home Assistant's
   replay gate then refuses those rows. A queued tamper alert would also
   wait behind the backlog. The function never buffers either: no
   `publish_or_queue(` and no `s_offline_q.push(` in its body.
2. The planner's live and backfill sends (`send_live` / `send_backfill` in
   csi_event_egress.cpp) publish through `mqtt_publish_event_live()`, never
   through the buffering `mqtt_publish_event()`.
3. In `csi_event_egress_pump()`, each dequeued row (`xQueueReceive(`)
   publishes its tamper bridge (`mqtt_publish_tamper(`, once in the pump)
   BEFORE it is routed (`route(`, whose body commits it to the planner
   through one `s_backfill.commit(`, or holds it in RAM; the pump never
   calls `s_backfill.commit(` itself). Between the dequeue and that publish
   there is no control flow (no `if`, `continue`, `return`, ...) and
   nothing reads the backfill's state (`s_backfill`, `s_replay_run`,
   `s_dest_epoch`, `s_port`, `csi_event_log::`, the RAM hold `s_hold`, the
   card wait `s_card_wait`, `s_not_owed_at_open`) or the link state
   (`link.connected`, `mqtt_connected(`); `s_backfill.pending(` is not read
   anywhere before it. The `if` around the publish tests only
   `link.accepting`, that the body built, and the boot-story filter — so an
   `if (false ...` decoy, or a gate on the backlog, is refused. So a tamper
   alert never waits on the card or the backlog, and it queues through an
   outage. The bridge publishes with retained=false: a retained copy would
   re-fire Home Assistant's edge-latched tamper sensors on every restart. The backfill pass (`s_backfill.pass(`) runs after the row is
   committed.

The host test also takes three glue values from its model that the planner
cannot check for itself:

4. The id floor. `current_link()` sets `link.id_floor` once, from
   `s_id_floor_stored` (the allocator's floor as NVS holds it), and the pump
   takes its link from `current_link()`; `csi_event_egress_begin()` calls
   `restore_event_id_floor()` and then hands `s_id_floor_stored` to
   `s_backfill.begin(` as its floor. A zero there would let the ceiling pass
   the floor once the two strides fall out of step (a failed NVS write),
   and a new boot's first ids would read as delivered. And the allocator's
   next id (backlog F46): `current_link()` sets `link.id_next` once, from
   `csi_event_get_next_event_id()`, and the pump hands that `link` to
   `s_backfill.card_open(`. Without it the planner trusts only the ids it
   saw committed this boot, and a forged card line is the only thing it
   would have to go on for the rest. `restore_event_id_floor()` restores
   `csi_event_id_floor::boot_floor(<floor>, <delivery ceiling>)`, the
   ceiling read from `kNvsKeyDelivered`: the host test's model boots that
   way (a boot whose floor writes failed while its ceiling writes did not
   must not reissue ids Home Assistant has).
5. The broker-change epoch, in the pump. Before any row is dequeued, an
   `if` whose `||` condition holds `!link.accepting` and a comparison of
   `s_dest_epoch` with `mqtt_destination_epoch()` calls
   `s_backfill.not_owed(` and stores the new epoch. Without it a new broker
   is sent the old one's backlog. The one other term it may hold is
   `opened_unowed` (a change made before the card's log opened, applied
   when it opens, backlog F104): any other term could drop the backlog
   every pass.
6. The epoch itself, in securacv_mqtt.cpp. `apply_pending_reload()` bumps
   `s_destination_epoch` under an `if` on the same flag that guards the
   offline queue's flush (`s_offline_q.clear(`), and
   `mqtt_destination_epoch()` returns it.

Rule 3 holds the stretch from the dequeue to the bridge. The final review
got past it with edits that never reach that stretch: a dequeue loop that
stops, or a budget of zero, while a backfill runs; an early `return` from
the pump; a link muted before the loop; and a boot-story filter that
swallows every kind. Each one makes every tamper alert (and every row) wait
for the whole backlog, and a long backfill then fills the 8-deep egress
queue and drops them. So:

7. The pump's prefix. Its link is `const` and comes from `current_link()`.
   The dequeue loop's header is exactly
   `for (int budget = kPumpBudget; budget > 0; --budget)`. Before that
   loop, outside the card-poll `switch`, the card wait's expiry (an `if`
   on `s_card_wait` and `kCardWaitMs` that neither leaves nor loops) and
   the epoch `if` (rule 5), no statement reads the backfill's or the link's
   state (the rule-3 list), and nothing leaves or loops (`return`,
   `continue`, `break`, `goto`, `for`, `while`, `do`) but the opening
   `if (!s_queue) return;`.
   `boot_story_bridged_elsewhere()` is one `return` of
   `strcmp(kind, "...") == 0` terms, naming exactly the three boot kinds
   the system.integrity story already narrates (`power_loss`, `watchdog`,
   `unexpected_reboot`).

The modules' boot (sweep F93) is the last rule. Registration initializes
no CSI module, and the library ticks none before its init, so on the canary
the boot order is: the floor, then the modules and their init, then the
first tick. `firmware/tests_host/test_csi_module_boot.cpp` boots the real
bridge in that order but cannot compile `main.cpp`:

8. The boot. In `firmware/canary/src/main.cpp`'s `setup()`,
   `csi_event_egress_begin();` (it restores the event-id floor) and
   `securacv_csi_modules_init();` each appear once, in that order, both
   before `csi::set_features_callback(` (the first window's tick) and
   `csi::start(`. In the bridge
   (`firmware/canary/src/csi_modules_integration.cpp`),
   `securacv_csi_modules_init()` runs `init_modules_from_nvs();` once,
   after its last `csi_module_register(` and `ble_scout_init(`, as a
   statement of its own body (no `if`, block or `#if` around it), and
   `init_modules_from_nvs()` holds the tree's one `csi_module_init_all(`
   call, handed the boot's settings session (`&boot`), so every module's
   init() reads through one NVS handle. Across `firmware/canary/src` and
   `firmware/canary/lib` those are the only calls of `csi_module_init_all(`
   and `init_modules_from_nvs(`, and `setup()`'s the only call of
   `securacv_csi_modules_init(`.

A planned restart is the tenth (sweep F92). A CSI bundle lives in RAM until
it closes, up to ten minutes, and the egress commits through a queue and a
RAM hold a restart wipes, so `csi_event_egress_flush_for_restart()` commits
every open bundle and pumps the egress dry, bounded by a budget
(`test_canary_event_egress.cpp` drives it on the real source). No host suite
compiles `main.cpp`, where the restarts are:

10. The planned restart. `main.cpp`'s `flush_events_before_restart()` is,
    comments and whitespace aside, exactly `#if FEATURE_CSI` /
    `#if FEATURE_WATCHDOG` / `esp_task_wdt_reset();` / `#endif` /
    `[(void)]csi_event_egress_flush_for_restart(kCsiEventEgressRestartBudgetMs);`
    / `#endif`: the watchdog reset first, the one-second budget, no gate.
    Across `firmware/canary/src` and `firmware/canary/lib` that is the only
    call of `csi_event_egress_flush_for_restart(`. In `deliberate_restart_now()`
    (POST /api/reboot and the serial 'x'), `flush_events_before_restart();`
    is a statement of the body's own, once, before
    `witness_persist_chain_state();`, `mqtt_disconnect();` and
    `ESP.restart();`, so the flushed rows reach the card and the broker
    before the link closes. And every `ESP.restart(` in `main.cpp` is in
    `factory_reset()` or `safe_mode_clear_and_restart()` (a reset flushes
    nothing, as before; safe mode runs no CSI), or has
    `flush_events_before_restart();` and then `witness_persist_chain_state();`
    before it, both at the top of its own innermost block: a flushed bundle
    is a witness record, and the chain head reaches NVS only every few
    records (sweep F92's review). Every deep sleep (`lowpower_enter_deep_sleep(`,
    `esp_deep_sleep_start(`; its wake is a reset) takes the same pair, or is
    the power policy's, in the block of `if (policy_should_deep_sleep() &&
    !power_is_charging())`, which flushes nothing (documented). A restart or
    a sleep added to the loop later must take one or the other.

Rule 1 holds the live send's refusal; the other half of the order is what a
buffered publish does while the offline queue still drains (backlog F107).
Every row the egress hands over off the card (its RAM hold's flush included)
goes through `mqtt_publish_event()`, and before F107 nothing held that a row
sent then joins the back of the queue rather than going live past the
outage's queued rows: both host tests transcribed the branch, so deleting it
from `securacv_mqtt.cpp` kept every gate green. The order now lives in
`firmware/common/mqtt/mqtt_offline_queue.h`'s `publish_or_queue()`, which
`test_mqtt_offline_queue.cpp`, `test_csi_event_backfill.cpp` and
`test_canary_event_egress.cpp` compile:

9. The publish-or-queue order. In `mqtt_offline_queue.h`'s
   `publish_or_queue()`, one `if (link_up && !q.empty())` whose statement is
   `if (q.push(kind, retained, payload)) return true;` comes before the one
   live `send()`, and that send is guarded by `link_up &&`. In
   `securacv_mqtt.cpp`, the static `publish_or_queue()` is the one statement
   `return mqtt_offline_queue::publish_or_queue(s_offline_q,
   s_mqtt.connected(), kind, retained, payload, [&]() { return
   s_mqtt.publish(topic, payload, retained); }, offline_queue_ensure);` and
   pushes nothing itself; `mqtt_publish_event()` and `mqtt_publish_tamper()`
   end `return publish_or_queue(mqtt_offline_queue::KIND_EVENT,
   s_topic_events, ...)` (`KIND_TAMPER`, `s_topic_tamper`) and call neither
   `s_mqtt.publish(` nor `s_offline_q.push(`. Its mutations run on
   `securacv_mqtt.cpp` and the header together.

## It proves it bites

Each run applies a set of mutations to the sources, in memory, and requires
the check to fail on every one (rule 8 has its own set, on `main.cpp` and
the bridge, rule 9 on `securacv_mqtt.cpp` and the header, and rule 10 on
`main.cpp`). The reviewers' edits are in that set. So
the check is proven against the code as it stands. If a refactor moves an
anchor a mutation needs, the run fails and says so; it does not pass quietly.

Run locally:  python3 firmware/scripts/check_event_egress_order.py   (repo root)
CI:           firmware.yml "CSI Sketch Copy Sync", via check_csi_rules.sh
"""

from __future__ import annotations

import functools
import re
import sys
from pathlib import Path
from typing import Callable

REPO = Path(__file__).resolve().parents[2]
MQTT_CPP = "firmware/canary/lib/securacv_mqtt/src/securacv_mqtt.cpp"
EGRESS_CPP = "firmware/canary/src/csi_event_egress.cpp"
MAIN_CPP = "firmware/canary/src/main.cpp"
BRIDGE_CPP = "firmware/canary/src/csi_modules_integration.cpp"
QUEUE_H = "firmware/common/mqtt/mqtt_offline_queue.h"
CANARY_DIRS = ("firmware/canary/src", "firmware/canary/lib")


class AnchorMissing(Exception):
    """A self-test mutation no longer finds the code it mutates."""


def blank_comments_and_strings(src: str) -> str:
    """Comments and the insides of string/char literals become spaces.

    Offsets and newlines are kept, so a position in the result is the same
    position in the source (the mutations below rely on that).
    """
    out: list[str] = []
    i, n = 0, len(src)
    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(re.sub(r"[^\n]", " ", src[i:j]))
            i = j
        elif src[i] in "\"'":
            quote = src[i]
            j = i + 1
            while j < n and src[j] != quote and src[j] != "\n":
                j += 2 if src[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(quote + " " * max(0, j - i - 2) + (quote if j - i >= 2 else ""))
            i = j
        else:
            out.append(src[i])
            i += 1
    return "".join(out)


def bodies(code: str, signature: str) -> list[tuple[int, int]]:
    """(start, end) of the body of every definition matching `signature`
    (a regex that ends just before the opening brace), braces excluded."""
    return list(_body_spans(code, signature))


# The self-tests re-check the same unchanged texts once per mutation: scan
# each (text, signature) once. A fresh list goes back to every caller.
@functools.lru_cache(maxsize=4096)
def _body_spans(code: str, signature: str) -> tuple[tuple[int, int], ...]:
    spans = []
    for m in re.finditer(signature + r"\s*\{", code):
        open_at = m.end() - 1
        depth = 0
        for j in range(open_at, len(code)):
            if code[j] == "{":
                depth += 1
            elif code[j] == "}":
                depth -= 1
                if depth == 0:
                    spans.append((open_at + 1, j))
                    break
    return tuple(spans)


def top_level_terms(cond: str, op: str) -> list[str]:
    """Split `cond` on `op` where it is not nested in parentheses."""
    terms, depth, start, i = [], 0, 0, 0
    while i < len(cond):
        c = cond[i]
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
        elif depth == 0 and cond.startswith(op, i):
            terms.append(cond[start:i])
            start = i + len(op)
            i += len(op)
            continue
        i += 1
    terms.append(cond[start:])
    return terms


def squash(text: str) -> str:
    return re.sub(r"\s+", "", text)


def matching_paren(text: str, open_at: int) -> int:
    """Index of the ')' closing the '(' at `open_at`, or -1."""
    depth = 0
    for j in range(open_at, len(text)):
        if text[j] == "(":
            depth += 1
        elif text[j] == ")":
            depth -= 1
            if depth == 0:
                return j
    return -1


def unwrap(term: str) -> str:
    """`((x))` -> `x`, whitespace removed; `(a)||(b)` is left alone."""
    term = squash(term)
    while term.startswith("(") and matching_paren(term, 0) == len(term) - 1:
        term = term[1:-1]
    return term


def enclosing_if(text: str, pos: int) -> tuple[int, str, int, int] | None:
    """The innermost `if (...)` whose condition or controlled statement holds
    `pos`: (where the `if` starts, its condition, where its statement starts,
    where it ends)."""
    for m in reversed([m for m in re.finditer(r"\bif\s*\(", text) if m.start() < pos]):
        close = matching_paren(text, m.end() - 1)
        if close < 0:
            continue
        k = close + 1
        while k < len(text) and text[k].isspace():
            k += 1
        if k < len(text) and text[k] == "{":
            depth, end = 0, -1
            for j in range(k, len(text)):
                if text[j] == "{":
                    depth += 1
                elif text[j] == "}":
                    depth -= 1
                    if depth == 0:
                        end = j + 1
                        break
        else:
            end = text.find(";", k)
            end = end + 1 if end >= 0 else -1
        if end >= 0 and m.end() <= pos < end:
            return m.start(), text[m.end():close], close + 1, end
    return None


def top_level_statement(body: str, pos: int) -> bool:
    """`pos` starts a statement of `body` itself: inside no nested `{}`
    block or open `#if`, and not the statement an unbraced `if`, `else`,
    `for` or `while` controls (the code before it ends in `;`, `{` or `}`)."""
    head = body[:pos]
    if head.count("{") != head.count("}"):
        return False
    depth = 0
    for line in head.splitlines():
        directive = line.strip()
        if re.match(r"#\s*if", directive):
            depth += 1
        elif re.match(r"#\s*endif\b", directive):
            depth -= 1
    if depth != 0:
        return False
    code = "\n".join(ln for ln in head.splitlines() if not ln.strip().startswith("#")).rstrip()
    return code == "" or code[-1] in ";{}"


def call_args(text: str, call: str) -> list[str] | None:
    """The top-level arguments of the first `call` (e.g. `f(`), squashed."""
    at = text.find(call)
    if at < 0:
        return None
    close = matching_paren(text, at + len(call) - 1)
    if close < 0:
        return None
    return [squash(a) for a in top_level_terms(text[at + len(call):close], ",")]


# Signatures, matched against the blanked source.
SIG_LIVE = r"\bbool\s+mqtt_publish_event_live\s*\([^)]*\)"
SIG_PUMP = r"\bvoid\s+csi_event_egress_pump\s*\(\s*(?:void)?\s*\)"
SIG_BEGIN = r"\bvoid\s+csi_event_egress_begin\s*\(\s*(?:void)?\s*\)"
SIG_CURRENT_LINK = r"\bcsi_event_backfill::Link\s+current_link\s*\(\s*(?:void)?\s*\)"
SIG_SEND_LIVE = r"\bsend_live\s*\([^)]*\)\s*(?:override\s*)?"
SIG_SEND_BACKFILL = r"\bsend_backfill\s*\([^)]*\)\s*(?:override\s*)?"
SIG_RELOAD = r"\bvoid\s+apply_pending_reload\s*\(\s*(?:void)?\s*\)"
SIG_EPOCH = r"\buint32_t\s+mqtt_destination_epoch\s*\(\s*(?:void)?\s*\)"
SIG_BOOT_STORY = r"\bbool\s+boot_story_bridged_elsewhere\s*\(\s*const\s+char\s*\*\s*kind\s*\)"
SIG_RESTORE = r"\bvoid\s+restore_event_id_floor\s*\(\s*(?:void)?\s*\)"
SIG_ROUTE = r"\bvoid\s+route\s*\([^)]*\)"
SIG_SETUP = r"\bvoid\s+setup\s*\(\s*(?:void)?\s*\)"
SIG_LOOP = r"\bvoid\s+loop\s*\(\s*(?:void)?\s*\)"
SIG_MODULES_INIT = r"\bbool\s+securacv_csi_modules_init\s*\(\s*(?:void)?\s*\)"
SIG_MODULES_FEED = r"\bvoid\s+securacv_csi_modules_feed\s*\([^)]*\)"
SIG_BOOT_INIT_FN = r"\bsize_t\s+init_modules_from_nvs\s*\(\s*(?:void)?\s*\)"
SIG_WRAPPER = r"\bstatic\s+bool\s+publish_or_queue\s*\([^)]*\)"
SIG_SHARED_ORDER = r"\binline\s+bool\s+publish_or_queue\s*\([^)]*\)"
SIG_PUB_EVENT = r"\bbool\s+mqtt_publish_event\s*\([^)]*\)"
SIG_PUB_TAMPER = r"\bbool\s+mqtt_publish_tamper\s*\([^)]*\)"

# What the tamper bridge's `if` may test (each `&&` term, squashed).
BRIDGE_TERMS = (
    r"link\.accepting",
    r"csi_event_wire::build_tamper_bridge_body\(.*\)>0",
    r"!boot_story_bridged_elsewhere\(.*\)",
)
# The backfill's and the link's state: none of it may stand between a
# dequeued row and its tamper bridge.
BACKLOG_STATE = ("s_backfill", "s_replay_run", "s_dest_epoch", "s_port", "csi_event_log::",
                 "s_hold", "s_card_wait", "s_not_owed_at_open",
                 "link.connected", "mqtt_connected(")
CONTROL_FLOW = r"\b(?:if|else|for|while|do|switch|return|continue|break|goto)\b"
# The allocator's floor as NVS holds it, read atomically or plainly.
FLOOR_READ = r"__atomic_load_n\(&s_id_floor_stored,[A-Z_]+\)|s_id_floor_stored"
# Rule 7: the dequeue loop, squashed; what may not happen before it; and the
# kinds the boot-story filter may name (system.integrity narrates these).
PUMP_LOOP = "for(intbudget=kPumpBudget;budget>0;--budget)"
PREFIX_FLOW = r"\b(?:return|continue|break|goto|for|while|do)\b"
BOOT_STORY_KINDS = {"power_loss", "watchdog", "unexpected_reboot"}


def the_body(code: str, signature: str, what: str, errors: list[str],
             need: str | None = None) -> tuple[int, int] | None:
    """The one non-empty definition of `what` (containing `need`, if given)."""
    spans = [s for s in bodies(code, signature) if code[s[0]:s[1]].strip()]
    if need is not None:
        spans = [s for s in spans if need in code[s[0]:s[1]]]
    if len(spans) != 1:
        errors.append(f"{what}: expected one definition with a body, found {len(spans)}")
        return None
    return spans[0]


def check_live_publish(mqtt_src: str, errors: list[str]) -> None:
    code = blank_comments_and_strings(mqtt_src)
    span = the_body(code, SIG_LIVE, f"{MQTT_CPP}: mqtt_publish_event_live()", errors)
    if span is None:
        return
    body = code[span[0]:span[1]]
    pub = body.find("s_mqtt.publish(")
    if pub < 0:
        errors.append(f"{MQTT_CPP}: mqtt_publish_event_live() has no s_mqtt.publish( call")
        return
    # An early refusal: `if (<cond>) return false;` (or `{ return false; }`)
    # before the publish, with the queue test as one term of an `||` chain.
    refused = False
    head = body[:pub]
    for m in re.finditer(r"\bif\s*\(", head):
        close = matching_paren(head, m.end() - 1)
        if close < 0 or not re.match(r"\s*\{?\s*return\s+false\s*;", head[close + 1:]):
            continue
        terms = [unwrap(t) for t in top_level_terms(unwrap(head[m.end():close]), "||")]
        if "!s_offline_q.empty()" in terms:
            refused = True
    if not refused:
        errors.append(
            f"{MQTT_CPP}: mqtt_publish_event_live() must `return false` while the offline queue "
            "holds records — an `if (... || !s_offline_q.empty()) return false;` before its "
            "publish. Without it a backfilled id overtakes queued rows with lower ids (Home "
            "Assistant's replay gate then refuses them) and a queued tamper alert waits behind "
            "the backlog.")
    for buffering in ("publish_or_queue(", "s_offline_q.push("):
        if buffering in body:
            errors.append(f"{MQTT_CPP}: mqtt_publish_event_live() must never buffer, "
                          f"but calls {buffering}")


def check_port_sends(egress_src: str, errors: list[str]) -> None:
    code = blank_comments_and_strings(egress_src)
    for sig, what in ((SIG_SEND_LIVE, "send_live"), (SIG_SEND_BACKFILL, "send_backfill")):
        span = the_body(code, sig, f"{EGRESS_CPP}: EgressPort::{what}()", errors)
        if span is None:
            continue
        body = code[span[0]:span[1]]
        if "mqtt_publish_event_live(" not in body or re.search(r"\bmqtt_publish_event\s*\(", body):
            errors.append(
                f"{EGRESS_CPP}: EgressPort::{what}() must publish through "
                "mqtt_publish_event_live() "
                "and never the buffering mqtt_publish_event(): the planner keeps an unsent row on "
                "the card and sends it in id order, which a buffered copy would break.")


def check_pump_order(egress_src: str, errors: list[str]) -> None:
    code = blank_comments_and_strings(egress_src)
    span = the_body(code, SIG_PUMP, f"{EGRESS_CPP}: csi_event_egress_pump()", errors,
                    need="xQueueReceive(")
    if span is None:
        return
    body = code[span[0]:span[1]]
    where = f"{EGRESS_CPP}: csi_event_egress_pump()"
    deq = body.find("xQueueReceive(")
    tamper = body.find("mqtt_publish_tamper(", deq)
    routes = [m.start() for m in re.finditer(r"\broute\s*\(", body)]
    commit = routes[0] if len(routes) == 1 and routes[0] > deq else -1
    if body.count("xQueueReceive(") != 1:
        errors.append(f"{where}: expected one row dequeue (xQueueReceive), "
                      f"found {body.count('xQueueReceive(')}")
        return
    if "s_backfill.commit(" in body:
        errors.append(f"{where}: the pump commits a row itself (s_backfill.commit) — every "
                      "dequeued row goes through route(), after its tamper bridge")
    if tamper < 0 or commit < 0:
        errors.append(f"{where}: each dequeued row must publish its tamper bridge "
                      "(mqtt_publish_tamper) and then be routed, once (route)")
        return
    if tamper > commit:
        errors.append(f"{where}: the tamper bridge must publish BEFORE the row is routed "
                      "to the planner — a tamper alert never waits on the card or the backlog")
    bridge_args = call_args(body, "mqtt_publish_tamper(")
    if bridge_args is None or len(bridge_args) != 2 or bridge_args[1] != "false":
        errors.append(f"{where}: the tamper bridge publishes with retained=false — an event, "
                      "not a state; a retained copy re-fires HA's edge-latched tamper sensors on "
                      "every HA restart")
    if body.count("mqtt_publish_tamper(") != 1:
        errors.append(f"{where}: expected one tamper bridge publish (mqtt_publish_tamper), "
                      f"found {body.count('mqtt_publish_tamper(')} — a second one is either a "
                      "decoy or a duplicate alert")
    between = body[deq:tamper]
    for gate in BACKLOG_STATE:
        if gate in between:
            errors.append(f"{where}: the tamper bridge must not be gated on `{gate}` — it "
                          "publishes (or queues through an outage) whatever the backfill is doing")
    # The card poll may read it (a close while rows wait starts the card wait,
    # backlog F104); rule 7 holds that switch to never leave the pump.
    before = body[:tamper]
    sw = re.search(r"\bswitch\s*\(\s*csi_event_log::poll\(", before)
    if sw:
        open_b = before.find("{", matching_paren(before, before.find("(", sw.start())))
        depth = 0
        for j in range(open_b, len(before)):
            depth += {"{": 1, "}": -1}.get(before[j], 0)
            if depth == 0:
                before = before[:sw.start()] + before[j + 1:]
                break
    if "s_backfill.pending(" in before:
        errors.append(f"{where}: s_backfill.pending() is read before the tamper bridge — "
                      "the bridge must not depend on the backlog")
    # Nothing between the dequeue statement and the bridge's `if` may branch
    # (a `continue` would skip the bridge), and that `if` may test only what
    # BRIDGE_TERMS allows (an `if (false ...` decoy is refused here).
    dequeue_if = enclosing_if(body, deq)
    bridge_if = enclosing_if(body, tamper)
    if dequeue_if is None or bridge_if is None or bridge_if[0] < dequeue_if[3] or \
            not bridge_if[2] <= tamper < bridge_if[3]:
        errors.append(f"{where}: the row dequeue and the tamper bridge must each be an `if` "
                      "statement, the bridge's after the dequeue's, with the publish as its "
                      "statement")
    else:
        flow = re.search(CONTROL_FLOW, body[dequeue_if[3]:bridge_if[0]])
        if flow:
            errors.append(f"{where}: `{flow.group(0)}` between the row dequeue and the tamper "
                          "bridge — every dequeued row reaches the bridge")
        for term in top_level_terms(unwrap(bridge_if[1]), "&&"):
            if not any(re.fullmatch(ok, unwrap(term)) for ok in BRIDGE_TERMS):
                errors.append(f"{where}: the tamper bridge is gated on `{unwrap(term)}` — it may "
                              "test only link.accepting, that the body built and the boot-story "
                              "filter")
    passes = body.find("s_backfill.pass(", commit if commit >= 0 else 0)
    if passes < 0:
        errors.append(f"{where}: the backfill pass (s_backfill.pass) must run after the rows "
                      "are committed")
    span = the_body(code, SIG_ROUTE, f"{EGRESS_CPP}: route()", errors)
    if span is not None and code[span[0]:span[1]].count("s_backfill.commit(") != 1:
        errors.append(f"{EGRESS_CPP}: route() must commit the row to the planner through one "
                      "s_backfill.commit() (or hold it in RAM)")


def check_floor_glue(egress_src: str, errors: list[str]) -> None:
    """Rule 4: the planner is given the allocator's floor, at boot and every pass."""
    code = blank_comments_and_strings(egress_src)
    span = the_body(code, SIG_CURRENT_LINK, f"{EGRESS_CPP}: current_link()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        sets = re.findall(r"\blink\.id_floor\s*=(?!=)([^;]*);", body)
        if len(sets) != 1 or not re.fullmatch(FLOOR_READ, squash(sets[0])):
            errors.append(
                f"{EGRESS_CPP}: current_link() must set link.id_floor once, from "
                "s_id_floor_stored (the allocator's floor as NVS holds it) — the planner caps its "
                "ceiling there, so a new boot's first ids are never read as delivered")
        nexts = re.findall(r"\blink\.id_next\s*=(?!=)([^;]*);", body)
        if len(nexts) != 1 or squash(nexts[0]) != "csi_event_get_next_event_id()":
            errors.append(
                f"{EGRESS_CPP}: current_link() must set link.id_next once, from "
                "csi_event_get_next_event_id() — the planner never sends or credits a card line "
                "at or above it, so a forged id near 0xFFFFFFFF never goes out under this "
                "device's key (backlog F46)")
    span = the_body(code, SIG_RESTORE, f"{EGRESS_CPP}: restore_event_id_floor()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        reads = dict((m.group(2), m.group(1)) for m in re.finditer(
            r"\b(\w+)\s*=\s*\(uint32_t\)\s*prefs\.getULong\(\s*(kNvsKey\w+)\s*,", body))
        args = call_args(body, "csi_event_id_floor::boot_floor(")
        sets = call_args(body, "csi_event_set_event_id_floor(")
        if args is None or len(args) != 2 or sets is None or \
                not sets[0].startswith("csi_event_id_floor::boot_floor(") or \
                args[0] != reads.get("kNvsKeyEventId") or args[1] != reads.get("kNvsKeyDelivered"):
            errors.append(f"{EGRESS_CPP}: restore_event_id_floor() must restore "
                          "csi_event_set_event_id_floor(csi_event_id_floor::boot_floor(<floor>, "
                          "<ceiling>)) from kNvsKeyEventId and kNvsKeyDelivered — the floor is held "
                          "above the delivery ceiling (backlog F46)")
    span_pump = the_body(code, SIG_PUMP, f"{EGRESS_CPP}: csi_event_egress_pump()", errors,
                         need="xQueueReceive(")
    if span_pump is not None:
        args = call_args(code[span_pump[0]:span_pump[1]], "s_backfill.card_open(")
        if args is None or len(args) != 3 or args[2] != "link":
            errors.append(f"{EGRESS_CPP}: csi_event_egress_pump() must hand its `link` (the "
                          "allocator's next id with it) to s_backfill.card_open() as the third "
                          "argument — the card's tail is clamped below it")
    span = the_body(code, SIG_PUMP, f"{EGRESS_CPP}: csi_event_egress_pump()", errors,
                    need="xQueueReceive(")
    if span is not None:
        body = code[span[0]:span[1]]
        if not re.search(r"\blink\s*=\s*current_link\s*\(\s*\)", body) or \
                re.search(r"\blink\.id_floor\s*=(?!=)", body):
            errors.append(f"{EGRESS_CPP}: csi_event_egress_pump() must take its link, id floor "
                          "included, from current_link()")
    span = the_body(code, SIG_BEGIN, f"{EGRESS_CPP}: csi_event_egress_begin()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        args = call_args(body, "s_backfill.begin(")
        restore = body.find("restore_event_id_floor(")
        if args is None or len(args) != 3 or not re.fullmatch(FLOOR_READ, args[1]):
            errors.append(f"{EGRESS_CPP}: csi_event_egress_begin() must hand s_id_floor_stored "
                          "to s_backfill.begin() as its floor (the first-boot record starts "
                          "there)")
        elif restore < 0 or restore > body.find("s_backfill.begin("):
            errors.append(f"{EGRESS_CPP}: csi_event_egress_begin() must restore the id floor "
                          "from NVS (restore_event_id_floor) before s_backfill.begin() reads it")


def check_epoch_glue(egress_src: str, errors: list[str]) -> None:
    """Rule 5: a changed (or removed) broker drops the backlog, before any row."""
    code = blank_comments_and_strings(egress_src)
    span = the_body(code, SIG_PUMP, f"{EGRESS_CPP}: csi_event_egress_pump()", errors,
                    need="xQueueReceive(")
    if span is None:
        return
    body = code[span[0]:span[1]]
    where = f"{EGRESS_CPP}: csi_event_egress_pump()"
    call = body.find("s_backfill.not_owed(")
    guard = enclosing_if(body, call) if call >= 0 else None
    if guard is None or body.count("s_backfill.not_owed(") != 1:
        errors.append(f"{where}: must call s_backfill.not_owed() once, under an `if` on the "
                      "broker (no broker, or a changed one) — what waited for one broker is not "
                      "the next one's to see")
        return
    epochs = ["mqtt_destination_epoch()"] + [
        m.group(1) for m in re.finditer(r"\b(\w+)\s*=\s*mqtt_destination_epoch\s*\(\s*\)", body)]
    terms = [unwrap(t) for t in top_level_terms(unwrap(guard[1]), "||")]
    is_compare = [any(t in (f"{e}!=s_dest_epoch", f"s_dest_epoch!={e}") for e in epochs)
                  for t in terms]
    if "!link.accepting" not in terms or not any(is_compare):
        errors.append(f"{where}: s_backfill.not_owed() must run when no broker is configured "
                      "(!link.accepting) OR the destination epoch moved (s_dest_epoch != "
                      "mqtt_destination_epoch()), as one `||` condition")
    for t, cmp in zip(terms, is_compare):
        if not cmp and t not in ("!link.accepting", "opened_unowed"):
            errors.append(f"{where}: s_backfill.not_owed() also runs on `{t}` — beyond no broker "
                          "and a changed one, only a change seen before the card's log opened "
                          "(opened_unowed) may drop the backlog")
    if not re.search(r"\bs_dest_epoch\s*=(?!=)", body[guard[2]:guard[3]]):
        errors.append(f"{where}: the not_owed() branch must store the new epoch in s_dest_epoch, "
                      "or it drops the backlog on every pass after a broker change")
    deq = body.find("xQueueReceive(")
    if deq >= 0 and call > deq:
        errors.append(f"{where}: s_backfill.not_owed() must run before the rows are dequeued, "
                      "so a row committed for the new broker is not dropped with the old backlog")


def check_destination_epoch(mqtt_src: str, errors: list[str]) -> None:
    """Rule 6: the epoch moves exactly when the offline queue would be flushed."""
    code = blank_comments_and_strings(mqtt_src)
    span = the_body(code, SIG_EPOCH, f"{MQTT_CPP}: mqtt_destination_epoch()", errors)
    if span is not None and squash(code[span[0]:span[1]]) != "returns_destination_epoch;":
        errors.append(f"{MQTT_CPP}: mqtt_destination_epoch() must return s_destination_epoch")
    span = the_body(code, SIG_RELOAD, f"{MQTT_CPP}: apply_pending_reload()", errors)
    if span is None:
        return
    body = code[span[0]:span[1]]
    bumps = list(re.finditer(r"\+\+\s*s_destination_epoch\b|\bs_destination_epoch\s*\+\+", body))
    clear = body.find("s_offline_q.clear(")
    bump_if = enclosing_if(body, bumps[0].start()) if len(bumps) == 1 else None
    clear_if = enclosing_if(body, clear) if clear >= 0 else None
    flag = unwrap(bump_if[1]) if bump_if else ""
    if not re.fullmatch(r"\w+", flag) or clear_if is None or \
            flag not in [unwrap(t) for t in top_level_terms(unwrap(clear_if[1]), "&&")]:
        errors.append(
            f"{MQTT_CPP}: apply_pending_reload() must bump s_destination_epoch once, under an "
            "`if` on the same flag that flushes the offline queue (s_offline_q.clear) — the SD "
            "event log's backfill drops its backlog on exactly the broker changes the queue does")


def check_pump_prefix(egress_src: str, errors: list[str]) -> None:
    """Rule 7: nothing before the dequeue loop can hold the rows back."""
    code = blank_comments_and_strings(egress_src)
    span = the_body(code, SIG_PUMP, f"{EGRESS_CPP}: csi_event_egress_pump()", errors,
                    need="xQueueReceive(")
    if span is None:
        return
    body = code[span[0]:span[1]]
    where = f"{EGRESS_CPP}: csi_event_egress_pump()"
    if not re.search(r"\bconst\s+csi_event_backfill::Link\s+link\s*=\s*current_link\s*\(\s*\)\s*;",
                     body) or re.search(r"\blink\s*\.\s*\w+\s*(?:[-+*/|&^]?=(?!=)|\+\+|--)", body):
        errors.append(f"{where}: the pump's link must be `const csi_event_backfill::Link link = "
                      "current_link();` and never written — a link muted while a backfill runs "
                      "holds every tamper alert behind the backlog")
    deq = body.find("xQueueReceive(")
    loops = [m for m in re.finditer(r"\bfor\s*\(", body) if m.start() < deq]
    if not loops:
        errors.append(f"{where}: the row dequeue must sit in the pump's budget loop")
        return
    loop = loops[-1]
    close = matching_paren(body, loop.end() - 1)
    if close < 0 or squash(body[loop.start():close + 1]) != PUMP_LOOP:
        errors.append(f"{where}: the dequeue loop's header must be exactly `{PUMP_LOOP}` "
                      "(squashed) — a budget or condition that looks at the backlog stops the "
                      "rows, tamper alerts included, while a backfill runs")
    # Before the loop: blank out the statements rules 3-5 already hold (the
    # card-poll switch, the epoch `if`) and the opening `if (!s_queue) return;`,
    # then refuse backlog/link state and any way out.
    prefix = list(body[:loop.start()])

    def blank(a: int, b: int) -> None:
        for k in range(a, b):
            if prefix[k] != "\n":
                prefix[k] = " "

    opening = re.match(r"(?:\s*#[^\n]*\n)*\s*if\s*\(\s*!\s*s_queue\s*\)\s*return\s*;", body)
    if opening:
        blank(0, opening.end())
    sw = re.search(r"\bswitch\s*\(\s*csi_event_log::poll\(", body[:loop.start()])
    if sw:
        close_sw = matching_paren(body, body.find("(", sw.start()))
        open_b = body.find("{", close_sw)
        depth, end_b = 0, -1
        for j in range(open_b, loop.start()):
            if body[j] == "{":
                depth += 1
            elif body[j] == "}":
                depth -= 1
                if depth == 0:
                    end_b = j + 1
                    break
        if close_sw > 0 and end_b > 0:
            blank(sw.start(), end_b)
    call = body.find("s_backfill.not_owed(")
    epoch_if = enclosing_if(body, call) if 0 <= call < loop.start() else None
    if epoch_if:
        blank(epoch_if[0], epoch_if[3])
    # The card wait's expiry (backlog F104): an `if` on s_card_wait and
    # kCardWaitMs, which may only end the wait and log, never leave or loop.
    for m in re.finditer(r"\bif\s*\(", body[:loop.start()]):
        close = matching_paren(body, m.end() - 1)
        cond = squash(body[m.end():close]) if close > 0 else ""
        if not cond.startswith("s_card_wait&&") or "kCardWaitMs" not in cond:
            continue
        expiry = enclosing_if(body, m.end())
        if expiry is None or expiry[3] > loop.start():
            continue
        flow = re.search(PREFIX_FLOW, body[expiry[2]:expiry[3]])
        if flow:
            errors.append(f"{where}: `{flow.group(0)}` in the card wait's expiry — it may only "
                          "end the wait, never hold the rows back")
        blank(expiry[0], expiry[3])
    rest = "".join(prefix)
    for gate in BACKLOG_STATE:
        if gate in rest:
            errors.append(f"{where}: `{gate}` is read before the dequeue loop, outside the card "
                          "poll and the broker-change check — the rows must not wait on it")
    flow = re.search(PREFIX_FLOW, rest)
    if flow:
        errors.append(f"{where}: `{flow.group(0)}` before the dequeue loop — only "
                      "`if (!s_queue) return;` may leave the pump before its rows")


def check_boot_story_filter(egress_src: str, errors: list[str]) -> None:
    """Rule 7: the bridge's one filter drops exactly the boot kinds."""
    code = blank_comments_and_strings(egress_src)
    span = the_body(code, SIG_BOOT_STORY, f"{EGRESS_CPP}: boot_story_bridged_elsewhere()", errors)
    if span is None:
        return
    shape = squash(code[span[0]:span[1]])
    kinds = re.findall(r'strcmp\(\s*kind\s*,\s*"([^"\\]*)"\s*\)', egress_src[span[0]:span[1]])
    if not re.fullmatch(r'returnstrcmp\(kind,""\)==0(?:\|\|strcmp\(kind,""\)==0)*;', shape) or \
            set(kinds) != BOOT_STORY_KINDS or len(kinds) != len(BOOT_STORY_KINDS):
        errors.append(
            f"{EGRESS_CPP}: boot_story_bridged_elsewhere() must be one `return` of "
            "`strcmp(kind, \"...\") == 0` terms naming exactly "
            f"{sorted(BOOT_STORY_KINDS)} — any other test, or kind, silences tamper bridges")


def call_sites(files: dict[str, str], name: str) -> list[str]:
    """The file of every call of `name(` (comments and strings blanked); a
    declaration or definition (`bool name(`, `size_t name(`) is not a call."""
    sites = []
    for path, src in files.items():
        if name not in src:
            continue
        code = blank_comments_and_strings(src)
        for m in re.finditer(r"\b" + name + r"\s*\(", code):
            if not re.search(r"\b(?:bool|size_t|void)\s+$", code[:m.start()]):
                sites.append(path)
    return sites


def check_boot(main_src: str, bridge_src: str, others: dict[str, str]) -> list[str]:
    """Rule 8 (sweep F93): the floor, then the modules and their boot init,
    then the first tick."""
    errors: list[str] = []
    code = blank_comments_and_strings(main_src)
    span = the_body(code, SIG_SETUP, f"{MAIN_CPP}: setup()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        begin, init = "csi_event_egress_begin();", "securacv_csi_modules_init();"
        b, i = body.find(begin), body.find(init)
        callback, start = body.find("csi::set_features_callback("), body.find("csi::start(")
        if body.count(begin) != 1 or body.count(init) != 1:
            errors.append(f"{MAIN_CPP}: setup() must call `{begin}` and `{init}` once each")
        elif not 0 <= b < i:
            errors.append(f"{MAIN_CPP}: setup() must restore the event-id floor (`{begin}`) "
                          f"before `{init}` registers the modules and runs their boot init — "
                          "anything they commit takes its id from the restored floor "
                          "(F46, F83, F93)")
        elif callback < 0 or start < 0 or not i < callback or not i < start:
            errors.append(f"{MAIN_CPP}: setup() must call `{init}` before "
                          "csi::set_features_callback( and csi::start( — the library ticks no "
                          "module before its boot init, so a window ahead of it is a dead "
                          "pipeline (F93)")
    code = blank_comments_and_strings(bridge_src)
    span = the_body(code, SIG_MODULES_INIT, f"{BRIDGE_CPP}: securacv_csi_modules_init()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        boot_init = "init_modules_from_nvs();"
        if body.count("init_modules_from_nvs(") != 1 or body.count(boot_init) != 1:
            errors.append(f"{BRIDGE_CPP}: securacv_csi_modules_init() must run the modules' boot "
                          f"init, `{boot_init}`, exactly once — registration initializes nothing, "
                          "so a stored setting would never apply on the canary (F93)")
        else:
            at = body.find(boot_init)
            last = max([m.start() for m in re.finditer(r"\bcsi_module_register\s*\(", body)] +
                       [m.start() for m in re.finditer(r"\bble_scout_init\s*\(", body)] + [-1])
            if last < 0 or at < last:
                errors.append(f"{BRIDGE_CPP}: securacv_csi_modules_init() must call `{boot_init}` "
                              "after its last csi_module_register( and ble_scout_init( — it "
                              "initializes only the modules registered so far (F93)")
            if not top_level_statement(body, at):
                errors.append(f"{BRIDGE_CPP}: `{boot_init}` must be a statement of "
                              "securacv_csi_modules_init()'s own body — no `if`, block or `#if` "
                              "around it: every boot initializes the modules (F93)")
    span = the_body(code, SIG_BOOT_INIT_FN, f"{BRIDGE_CPP}: init_modules_from_nvs()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        args = call_args(body, "csi_module_init_all(")
        if body.count("csi_module_init_all(") != 1 or args is None or len(args) != 1 or \
                not args[0].startswith("&"):
            errors.append(f"{BRIDGE_CPP}: init_modules_from_nvs() must call csi_module_init_all( "
                          "once, with the boot's settings session (`&boot`) — every module's "
                          "init() reads through one NVS handle, so a missing namespace costs one "
                          "open, not one per setting (F93)")
    files = dict(others)
    files[MAIN_CPP] = main_src
    files[BRIDGE_CPP] = bridge_src
    for name, home in (("csi_module_init_all", "init_modules_from_nvs()"),
                       ("init_modules_from_nvs", "securacv_csi_modules_init()")):
        sites = call_sites(files, name)
        if sites != [BRIDGE_CPP]:
            errors.append(f"firmware/canary: `{name}(` must be called once, in {BRIDGE_CPP}'s "
                          f"{home} (found {len(sites)}: "
                          f"{', '.join(sorted(set(sites))) or 'none'}) (F93)")
    sites = call_sites(files, "securacv_csi_modules_init")
    span = the_body(blank_comments_and_strings(main_src), SIG_SETUP, f"{MAIN_CPP}: setup()", [])
    in_setup = span is not None and \
        "securacv_csi_modules_init(" in blank_comments_and_strings(main_src)[span[0]:span[1]]
    if sites != [MAIN_CPP] or not in_setup:
        errors.append(f"firmware/canary: `securacv_csi_modules_init(` must be called once, in "
                      f"{MAIN_CPP}'s setup() (found {len(sites)}: "
                      f"{', '.join(sorted(set(sites))) or 'none'}) (F93)")
    return errors


SIG_FLUSH_HELPER = r"\bstatic\s+void\s+flush_events_before_restart\s*\(\s*(?:void)?\s*\)"
SIG_DELIBERATE = r"\bstatic\s+void\s+deliberate_restart_now\s*\(\s*(?:void)?\s*\)"
SIG_FACTORY_RESET = r"\bstatic\s+void\s+factory_reset\s*\([^)]*\)"
SIG_SAFE_MODE_RESTART = r"\bstatic\s+void\s+safe_mode_clear_and_restart\s*\(\s*(?:void)?\s*\)"
FLUSH_STMT = "flush_events_before_restart();"
PERSIST_STMT = "witness_persist_chain_state();"
EGRESS_FLUSH = "csi_event_egress_flush_for_restart"
# The one deep sleep that flushes nothing: the power policy's (rule 10).
POLICY_SLEEP_GATE = "policy_should_deep_sleep()&&!power_is_charging()"
STOPS = r"\b(?:ESP\s*\.\s*restart|lowpower_enter_deep_sleep|esp_deep_sleep_start)\s*\("
# Rule 10: the helper's whole body, comments blanked and whitespace removed.
FLUSH_HELPER_BODIES = tuple(
    "#ifFEATURE_CSI#ifFEATURE_WATCHDOGesp_task_wdt_reset();#endif"
    + cast + "csi_event_egress_flush_for_restart(kCsiEventEgressRestartBudgetMs);#endif"
    for cast in ("(void)", ""))


def innermost_block_start(code: str, pos: int) -> int:
    """Index just past the `{` of the innermost brace block holding `pos`."""
    depth = 0
    for j in range(pos - 1, -1, -1):
        if code[j] == "}":
            depth += 1
        elif code[j] == "{":
            if depth == 0:
                return j + 1
            depth -= 1
    return 0


def check_restart(main_src: str, others: dict[str, str]) -> list[str]:
    """Rule 10 (sweep F92): every planned restart flushes the open CSI
    bundles and drains the egress first."""
    errors: list[str] = []
    code = blank_comments_and_strings(main_src)
    span = the_body(code, SIG_FLUSH_HELPER, f"{MAIN_CPP}: flush_events_before_restart()", errors)
    if span is not None and squash(code[span[0]:span[1]]) not in FLUSH_HELPER_BODIES:
        errors.append(f"{MAIN_CPP}: flush_events_before_restart() must be exactly the watchdog "
                      f"reset (under FEATURE_WATCHDOG) then `{EGRESS_FLUSH}("
                      "kCsiEventEgressRestartBudgetMs);`, under FEATURE_CSI, and nothing else — "
                      "no gate, the one-second budget (F92)")
    files = dict(others)
    files[MAIN_CPP] = main_src
    sites = call_sites(files, EGRESS_FLUSH)
    if sites != [MAIN_CPP]:
        errors.append(f"firmware/canary: `{EGRESS_FLUSH}(` must be called once, in {MAIN_CPP}'s "
                      f"flush_events_before_restart() (found {len(sites)}: "
                      f"{', '.join(sorted(set(sites))) or 'none'}) — the loop task's planned "
                      "restarts are its only callers (F92)")
    span = the_body(code, SIG_DELIBERATE, f"{MAIN_CPP}: deliberate_restart_now()", errors)
    if span is not None:
        body = code[span[0]:span[1]]
        at = body.find(FLUSH_STMT)
        if body.count(FLUSH_STMT) != 1 or not top_level_statement(body, at):
            errors.append(f"{MAIN_CPP}: deliberate_restart_now() must call `{FLUSH_STMT}` once, as "
                          "a statement of its own body — POST /api/reboot and the serial 'x' "
                          "commit the open bundles and drain the egress first (F92)")
        else:
            for later in ("witness_persist_chain_state();", "mqtt_disconnect();", "ESP.restart();"):
                pos = body.find(later)
                if pos >= 0 and pos < at:
                    errors.append(f"{MAIN_CPP}: deliberate_restart_now() must call `{FLUSH_STMT}` "
                                  f"before `{later}` — the flushed rows reach the card and the "
                                  "broker before the link closes (F92)")
            if body.find("ESP.restart();") < 0:
                errors.append(f"{MAIN_CPP}: deliberate_restart_now() no longer restarts — the "
                              "rule's anchor moved; update check_event_egress_order.py rule 10")
    exempt = []
    for sig in (SIG_FACTORY_RESET, SIG_SAFE_MODE_RESTART):
        exempt += [s for s in bodies(code, sig) if code[s[0]:s[1]].strip()]
    for m in re.finditer(STOPS, code):
        stop = code[m.start():m.end() - 1].replace(" ", "")
        sleep = not stop.startswith("ESP")
        if not sleep and any(a <= m.start() < b for a, b in exempt):
            continue
        start = innermost_block_start(code, m.start())
        if sleep:
            gate = enclosing_if(code, m.start())
            if gate is not None and squash(gate[1]) == POLICY_SLEEP_GATE and gate[2] <= start:
                continue
        block = code[start:m.start()]
        flush = block.rfind(FLUSH_STMT)
        line = code.count("\n", 0, m.start()) + 1
        if flush < 0 or not top_level_statement(block, flush):
            errors.append(f"{MAIN_CPP}:{line}: `{stop}()` with no `{FLUSH_STMT}` before it in "
                          "its own block — every planned restart or sleep on the loop task "
                          "commits the open CSI bundles and drains the egress first; a reset or "
                          "safe mode restarts from factory_reset() or "
                          "safe_mode_clear_and_restart(), and only the power policy's sleep "
                          "skips it (F92)")
            continue
        persist = block.find(PERSIST_STMT, flush)
        if persist < 0 or not top_level_statement(block, persist):
            errors.append(f"{MAIN_CPP}:{line}: `{stop}()` after `{FLUSH_STMT}` with no "
                          f"`{PERSIST_STMT}` between them in its own block — the bundles the "
                          "flush commits are witness records, and the chain head must reach NVS "
                          "before the restart, or the next boot reuses their seqs (F92)")
    return errors


def lambda_body(arg: str) -> str | None:
    """The squashed body of a `[...](...) { ... }` lambda argument, or None."""
    m = re.fullmatch(r"\[[^\]]*\]\(\)(?:->bool)?\{(.*)\}", arg)
    return m.group(1) if m else None


def check_publish_order(mqtt_src: str, queue_src: str) -> list[str]:
    """Rule 9: the publish-or-queue order, shared and used (backlog F107)."""
    errors: list[str] = []
    # The order itself, in mqtt_offline_queue.h.
    code = blank_comments_and_strings(queue_src)
    where = f"{QUEUE_H}: publish_or_queue()"
    span = the_body(code, SIG_SHARED_ORDER, where, errors)
    if span is not None:
        body = code[span[0]:span[1]]
        sends = [m.start() for m in re.finditer(r"\bsend\s*\(\s*\)", body)]
        joins = []
        for m in re.finditer(r"\bif\s*\(", body):
            got = enclosing_if(body, m.end())
            if got is None or got[0] != m.start():
                continue
            terms = sorted(unwrap(t) for t in top_level_terms(unwrap(got[1]), "&&"))
            stmt = squash(body[got[2]:got[3]])
            if terms == ["!q.empty()", "link_up"] and \
                    "if(q.push(kind,retained,payload))returntrue;" in stmt:
                joins.append(got)
        if len(sends) != 1:
            errors.append(f"{where}: expected one live send (`send()`), found {len(sends)}")
        elif len(joins) != 1:
            errors.append(
                f"{where}: while the link is up and the offline queue still holds records, a new "
                "record must join its back: one `if (link_up && !q.empty()) { if (q.push(kind, "
                "retained, payload)) return true; }` (found "
                f"{len(joins)}). Without it a new event goes live ahead of the outage's queued "
                "rows, and Home Assistant's replay gate refuses every one of them.")
        else:
            if joins[0][3] > sends[0]:
                errors.append(f"{where}: the queued records' turn must come BEFORE the live send — "
                              "a record sent first overtakes the outage's queued rows")
            send_if = enclosing_if(body, sends[0])
            if send_if is None or "link_up" not in \
                    [unwrap(t) for t in top_level_terms(unwrap(send_if[1]), "&&")]:
                errors.append(f"{where}: the live send must be guarded by `link_up &&`")
    # The canary's MQTT layer runs it, for both of its queued surfaces.
    code = blank_comments_and_strings(mqtt_src)
    where = f"{MQTT_CPP}: publish_or_queue()"
    span = the_body(code, SIG_WRAPPER, where, errors)
    if span is not None:
        body = code[span[0]:span[1]]
        flat = squash(body)
        call = "returnmqtt_offline_queue::publish_or_queue("
        args = call_args(flat, "mqtt_offline_queue::publish_or_queue(")
        ok = flat.startswith(call) and args is not None and \
            matching_paren(flat, len(call) - 1) == len(flat) - 2 and flat.endswith(");")
        if ok:
            send = lambda_body(args[5]) if len(args) == 7 else None
            ensure = args[6] if len(args) == 7 else ""
            ok = args[:5] == ["s_offline_q", "s_mqtt.connected()", "kind", "retained", "payload"] \
                and send == "returns_mqtt.publish(topic,payload,retained);" \
                and (ensure == "offline_queue_ensure" or
                     lambda_body(ensure) == "offline_queue_ensure();")
        if not ok:
            errors.append(
                f"{where}: must be the one statement `return mqtt_offline_queue::publish_or_queue("
                "s_offline_q, s_mqtt.connected(), kind, retained, payload, [&]() { return "
                "s_mqtt.publish(topic, payload, retained); }, offline_queue_ensure);` — the order "
                "the egress host tests compile (backlog F107)")
        for extra in ("s_offline_q.push(", "s_offline_q.clear("):
            if extra in body:
                errors.append(f"{where}: must not call {extra} itself")
    for sig, name, kind, topic in ((SIG_PUB_EVENT, "mqtt_publish_event", "KIND_EVENT",
                                    "s_topic_events"),
                                   (SIG_PUB_TAMPER, "mqtt_publish_tamper", "KIND_TAMPER",
                                    "s_topic_tamper")):
        where = f"{MQTT_CPP}: {name}()"
        span = the_body(code, sig, where, errors)
        if span is None:
            continue
        body = code[span[0]:span[1]]
        args = call_args(body, "publish_or_queue(")
        last = squash(body).rsplit(";", 2)[-2] if ";" in body else ""
        if args is None or not last.startswith("returnpublish_or_queue(") or len(args) != 4 or \
                args[0] != f"mqtt_offline_queue::{kind}" or args[1] != topic:
            errors.append(f"{where}: must end `return publish_or_queue(mqtt_offline_queue::{kind}, "
                          f"{topic}, ...)` — the one way a {name.split('_')[-1]} leaves the "
                          "device, behind the outage's queued records")
        for bypass in ("s_mqtt.publish(", "s_offline_q.push("):
            if bypass in body:
                errors.append(f"{where}: calls {bypass} past the publish-or-queue order")
    return errors


def check(mqtt_src: str, egress_src: str) -> list[str]:
    errors: list[str] = []
    check_live_publish(mqtt_src, errors)
    check_port_sends(egress_src, errors)
    check_pump_order(egress_src, errors)
    check_floor_glue(egress_src, errors)
    check_epoch_glue(egress_src, errors)
    check_destination_epoch(mqtt_src, errors)
    check_pump_prefix(egress_src, errors)
    check_boot_story_filter(egress_src, errors)
    return errors


# ── Self-test: mutations the check must refuse ───────────────────────────


def mutate_in(src: str, signature: str, pattern: str, repl: str,
              need: str | None = None, count: int = 1) -> str:
    """Apply a regex substitution inside the (raw) body of one definition."""
    code = blank_comments_and_strings(src)
    spans = [s for s in bodies(code, signature) if code[s[0]:s[1]].strip()]
    if need is not None:
        spans = [s for s in spans if need in code[s[0]:s[1]]]
    if len(spans) != 1:
        raise AnchorMissing(f"definition {signature!r}")
    start, end = spans[0]
    new_body, n = re.subn(pattern, repl, src[start:end], count=count, flags=re.S)
    if n == 0:
        raise AnchorMissing(pattern)
    return src[:start] + new_body + src[end:]


Mutation = Callable[[str, str], "tuple[str, str]"]

MUTATIONS: list[tuple[str, Mutation]] = [
    # The review's edit: the live publish no longer waits for the queue.
    ("live publish ignores the offline queue",
     lambda m, e: (mutate_in(m, SIG_LIVE, r"\s*\|\|\s*!s_offline_q\.empty\(\)", ""), e)),
    ("live publish refuses only when down AND queued",
     lambda m, e: (mutate_in(m, SIG_LIVE, r"\|\|(\s*!s_offline_q\.empty\(\))", r"&&\1"), e)),
    ("live publish refuses on an EMPTY queue",
     lambda m, e: (mutate_in(m, SIG_LIVE, r"!(s_offline_q\.empty\(\))", r"\1"), e)),
    ("live publish falls back to buffering",
     lambda m, e: (mutate_in(m, SIG_LIVE, r"(return\s+s_mqtt\.publish\()",
                             "if (!s_mqtt.connected()) return publish_or_queue("
                             "mqtt_offline_queue::KIND_EVENT, s_topic_events, json_payload, false);"
                             r" \1"), e)),
    ("backfill send uses the buffering publish",
     lambda m, e: (m, mutate_in(e, SIG_SEND_BACKFILL, r"\bmqtt_publish_event_live\(",
                                "mqtt_publish_event("))),
    ("live send uses the buffering publish",
     lambda m, e: (m, mutate_in(e, SIG_SEND_LIVE, r"\bmqtt_publish_event_live\(",
                                "mqtt_publish_event("))),
    # The review's other edit: the bridge waits for the backlog.
    ("tamper bridge gated on the backlog",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"if\s*\(\s*link\.accepting\s*&&",
                                "if (link.accepting && !s_backfill.pending() &&",
                                need="xQueueReceive("))),
    ("tamper bridge gated on a live link",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"if\s*\(\s*link\.accepting\s*&&",
                                "if (link.connected &&", need="xQueueReceive("))),
    ("row committed before its tamper bridge",
     lambda m, e: (m, mutate_in(
         mutate_in(e, SIG_PUMP, r"\n[ \t]*route\(to_record\(ev\),\s*link\);", "",
                   need="xQueueReceive("),
         SIG_PUMP, r"(xQueueReceive\([^;]*;)",
         r"\1 route(to_record(ev), link);", need="xQueueReceive("))),
    ("the pump commits a row directly, ahead of its bridge",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(xQueueReceive\([^;]*;)",
                                r"\1 (void)s_backfill.commit(to_record(ev), link, s_port);",
                                need="xQueueReceive("))),
    ("route() never commits a row",
     lambda m, e: (m, mutate_in(e, SIG_ROUTE,
                                r"const\s+csi_event_backfill::Route\s+r\s*=\s*"
                                r"s_backfill\.commit\(([^;]*)\);",
                                r"s_hold.push(\1); "
                                r"const csi_event_backfill::Route r = csi_event_backfill::Route::kHeld;"))),
    ("backfill pass before the rows",
     lambda m, e: (m, mutate_in(
         mutate_in(e, SIG_PUMP, r"s_backfill\.pass\(", "s_backfill.stats(",
                   need="xQueueReceive("),
         SIG_PUMP, r"(CommittedEvent\s+ev\s*;)", r"(void)s_backfill.pass(link, s_port); \1",
         need="xQueueReceive("))),
    # The re-review's edits: gates and decoys the first rule set let through.
    ("tamper bridge gated on the backfill's replay run",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"if\s*\(\s*link\.accepting\s*&&",
                                "if (link.accepting && s_replay_run == 0 &&",
                                need="xQueueReceive("))),
    ("tamper bridge moved after the commit behind an `if (false)` decoy",
     lambda m, e: (m, mutate_in(
         e, SIG_PUMP,
         r"(if\s*\(\s*link\.accepting\s*&&.*?mqtt_publish_tamper\([^;]*;\s*\})"
         r"(.*?route\([^;]*;)",
         r"if (false) mqtt_publish_tamper(tb, false);\2 \1", need="xQueueReceive("))),
    ("a dequeued row can skip its tamper bridge",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(char\s+tb\[128\]\s*;)",
                                r"\1 if (millis() == 0) continue;", need="xQueueReceive("))),
    ("current_link() drops the id floor",
     lambda m, e: (m, mutate_in(e, SIG_CURRENT_LINK, r"(link\.id_floor\s*=)[^;]*;", r"\1 0;"))),
    ("the pump overrides the link's id floor",
     lambda m, e: (m, mutate_in(e, SIG_PUMP,
                                r"const\s+(csi_event_backfill::Link\s+link\s*=\s*current_link\(\)\s*;)",
                                r"\1 link.id_floor = 0;", need="xQueueReceive("))),
    ("the pump builds its own link with no floor",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"=\s*current_link\(\)\s*;",
                                "= csi_event_backfill::Link{mqtt_accepting(), mqtt_connected(), "
                                "0, millis()};", need="xQueueReceive("))),
    ("current_link() drops the allocator's next id",
     lambda m, e: (m, mutate_in(e, SIG_CURRENT_LINK, r"(link\.id_next\s*=)[^;]*;", r"\1 0;"))),
    ("current_link() sets no allocator next id",
     lambda m, e: (m, mutate_in(e, SIG_CURRENT_LINK, r"\n[ \t]*link\.id_next\s*=[^;]*;", ""))),
    ("the card opens with a link that has no next id",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(s_backfill\.card_open\(\s*log_size\s*,\s*tail_id\s*,)\s*link\s*\)",
                                r"\1 csi_event_backfill::Link{})", need="xQueueReceive("))),
    ("the floor is restored without the delivery ceiling",
     lambda m, e: (m, mutate_in(e, SIG_RESTORE, r"boot_floor\(\s*persisted\s*,\s*delivered\s*\)",
                                "boot_floor(persisted, 0)"))),
    ("the floor is restored raw, below the id space",
     lambda m, e: (m, mutate_in(e, SIG_RESTORE,
                                r"csi_event_id_floor::boot_floor\(\s*persisted\s*,\s*delivered\s*\)",
                                "persisted"))),
    ("begin() hands the planner no floor",
     lambda m, e: (m, mutate_in(e, SIG_BEGIN, r"(s_backfill\.begin\(\s*ceiling\s*,).*?(,\s*s_port\s*\))",
                                r"\1 0\2"))),
    ("the id floor is restored after the planner starts",
     lambda m, e: (m, mutate_in(
         mutate_in(e, SIG_BEGIN, r"restore_event_id_floor\(\)\s*;", ""),
         SIG_BEGIN, r"(s_backfill\.begin\([^;]*;)", r"\1 restore_event_id_floor();"))),
    ("a broker change keeps the old backlog",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"\n[ \t]*s_backfill\.not_owed\([^;]*;", "",
                                need="xQueueReceive("))),
    ("the backlog is dropped on every pass",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"\|\|\s*opened_unowed\s*\)", "|| true)",
                                need="xQueueReceive("))),
    ("the tamper bridge waits for the card",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"if\s*\(\s*link\.accepting\s*&&",
                                "if (link.accepting && !s_card_wait &&", need="xQueueReceive("))),
    ("the card wait's expiry holds the rows back",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(kCardWaitMs\)\s*\{)",
                                r"\1 if (s_hold.count > 0) return;", need="xQueueReceive("))),
    ("the destination epoch is never compared",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"\s*\|\|\s*epoch\s*!=\s*s_dest_epoch", "",
                                need="xQueueReceive("))),
    ("the new destination epoch is never stored",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"\n[ \t]*s_dest_epoch\s*=\s*epoch\s*;", "",
                                need="xQueueReceive("))),
    ("the old backlog is dropped after the rows",
     lambda m, e: (m, mutate_in(
         e, SIG_PUMP, r"(if\s*\(\s*!link\.accepting[^{]*\{[^}]*\})(.*?)(const\s+size_t\s+replayed)",
         r"\2\1 \3", need="xQueueReceive("))),
    ("the destination epoch is never bumped",
     lambda m, e: (mutate_in(m, SIG_RELOAD,
                             r"if\s*\(\s*destination_changed\s*\)\s*s_destination_epoch\+\+\s*;",
                             ""), e)),
    ("the epoch moves only when the queue held records",
     lambda m, e: (mutate_in(m, SIG_RELOAD, r"if\s*\(\s*destination_changed\s*\)",
                             "if (!s_offline_q.empty() && destination_changed)"), e)),
    ("mqtt_destination_epoch() returns a constant",
     lambda m, e: (mutate_in(m, SIG_EPOCH, r"return\s+s_destination_epoch\s*;", "return 0;"), e)),
    ("the tamper bridge is retained",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(mqtt_publish_tamper\(\s*tb\s*,[^;]*?)false\s*\)",
                                r"\1true)", need="xQueueReceive("))),
    # The final review's edits: the rows held back before they reach rule 3.
    ("the dequeue loop stops while a backfill runs",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"budget\s*>\s*0\s*;", "budget > 0 && s_replay_run == 0;",
                                need="xQueueReceive("))),
    ("the dequeue budget is zero while a backfill runs",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"int\s+budget\s*=\s*kPumpBudget",
                                "int budget = s_replay_run ? 0 : kPumpBudget",
                                need="xQueueReceive("))),
    ("the pump returns before its rows while a backfill runs",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(CommittedEvent\s+ev\s*;)",
                                r"if (s_replay_run > 0) { s_replay_run += s_backfill.pass(link, s_port); "
                                r"return; } \1", need="xQueueReceive("))),
    ("the pump returns before its rows on a helper",
     lambda m, e: (m, mutate_in(e, SIG_PUMP, r"(CommittedEvent\s+ev\s*;)",
                                r"if (backlog_busy()) return; \1", need="xQueueReceive("))),
    ("the pump mutes its link while a backfill runs",
     lambda m, e: (m, mutate_in(e, SIG_PUMP,
                                r"const\s+(csi_event_backfill::Link\s+link\s*=\s*current_link\(\)\s*;)",
                                r"\1 if (s_replay_run) link.accepting = false;",
                                need="xQueueReceive("))),
    ("the boot-story filter swallows every kind while a backfill runs",
     lambda m, e: (m, mutate_in(e, SIG_BOOT_STORY, r"return\s+strcmp\(",
                                "if (backlog_busy()) return true;\n  return strcmp("))),
    ("the boot-story filter swallows an SD kind",
     lambda m, e: (m, mutate_in(e, SIG_BOOT_STORY, r"(==\s*0)\s*;",
                                r'\1 || strcmp(kind, "sd_removed") == 0;'))),
]


BootMutation = Callable[[str, str], "tuple[str, str]"]


def on_main(sig: str, pat: str, repl: str) -> BootMutation:
    return lambda mn, br: (mutate_in(mn, sig, pat, repl), br)


def on_bridge(sig: str, pat: str, repl: str) -> BootMutation:
    return lambda mn, br: (mn, mutate_in(br, sig, pat, repl))


BOOT_INIT_LINE = r"\n[ \t]*init_modules_from_nvs\(\);"
BOOT_INIT_CALL = r"(init_modules_from_nvs\(\);)"
BOOT_MUTATIONS: list[tuple[str, BootMutation]] = [
    ("the bridge never runs the modules' boot init",
     on_bridge(SIG_MODULES_INIT, BOOT_INIT_LINE, "")),
    ("the boot init runs before the modules register",
     lambda mn, br: (mn, mutate_in(mutate_in(br, SIG_MODULES_INIT, BOOT_INIT_LINE, ""),
                                   SIG_MODULES_INIT, r"(csi_event_set_privacy_ceiling\()",
                                   r"init_modules_from_nvs(); \1"))),
    ("the boot init runs before the last module registers",
     lambda mn, br: (mn, mutate_in(mutate_in(br, SIG_MODULES_INIT, BOOT_INIT_LINE, ""),
                                   SIG_MODULES_INIT, r"(csi_module_register\(tamper_events_module\(\)\);)",
                                   r"init_modules_from_nvs(); \1"))),
    ("the boot init runs only on a second call",
     on_bridge(SIG_MODULES_INIT, BOOT_INIT_CALL, r"if (s_initialized) \1")),
    ("the boot init sits in a block",
     on_bridge(SIG_MODULES_INIT, BOOT_INIT_CALL, r"{ if (!s_initialized) { \1 } }")),
    ("the boot init is compiled out on builds without the Scout",
     on_bridge(SIG_MODULES_INIT, BOOT_INIT_CALL,
               "\n#if defined(FEATURE_BLE_SCAN) && FEATURE_BLE_SCAN\n  \\1\n#endif\n")),
    ("the boot init reads every setting through a handle of its own",
     on_bridge(SIG_BOOT_INIT_FN, r"csi_module_init_all\(&boot\)", "csi_module_init_all(nullptr)")),
    ("the boot init initializes nothing",
     on_bridge(SIG_BOOT_INIT_FN, r"const\s+size_t\s+ran\s*=\s*csi_module_init_all\(&boot\);",
               "const size_t ran = 0;")),
    ("the feed runs the boot init again",
     on_bridge(SIG_MODULES_FEED, r"(csi_module_tick_all\(f\);)", r"init_modules_from_nvs(); \1")),
    ("the feed initializes every module",
     on_bridge(SIG_MODULES_FEED, r"(csi_module_tick_all\(f\);)", r"csi_module_init_all(nullptr); \1")),
    ("setup() registers the modules before it restores the floor",
     lambda mn, br: (mutate_in(mutate_in(mn, SIG_SETUP, r"\n[ \t]*csi_event_egress_begin\(\);", ""),
                               SIG_SETUP, r"(securacv_csi_modules_init\(\);)",
                               r"\1 csi_event_egress_begin();"), br)),
    ("setup() never restores the floor",
     on_main(SIG_SETUP, r"\n[ \t]*csi_event_egress_begin\(\);", "")),
    ("setup() installs the first tick before the modules' boot init",
     lambda mn, br: (mutate_in(mutate_in(mn, SIG_SETUP, r"\n[ \t]*securacv_csi_modules_init\(\);", ""),
                               SIG_SETUP, r"(csi::set_features_callback\(.*?\}\);)",
                               r"\1 securacv_csi_modules_init();"), br)),
    ("loop() initializes the modules again",
     on_main(SIG_LOOP, r"(securacv_csi_modules_tick\(\);)", r"\1 securacv_csi_modules_init();")),
]


def self_test_boot(main_src: str, bridge_src: str, others: dict[str, str]) -> list[str]:
    problems = []
    for name, mutate in BOOT_MUTATIONS:
        try:
            mn, br = mutate(main_src, bridge_src)
        except AnchorMissing as missing:
            problems.append(f"self-test: boot mutation '{name}' no longer applies "
                            f"(anchor {missing}) — the source changed shape; update this guard's "
                            "mutations with it")
            continue
        if (mn, br) == (main_src, bridge_src):
            problems.append(f"self-test: boot mutation '{name}' changed nothing")
        elif not check_boot(mn, br, others):
            problems.append(f"self-test: the check did not bite on boot mutation '{name}'")
    return problems


RestartMutation = Callable[[str], str]


def on_restart(sig: str, pat: str, repl: str) -> RestartMutation:
    return lambda mn: mutate_in(mn, sig, pat, repl)


FLUSH_LINE = r"\n[ \t]*flush_events_before_restart\(\);"
RESTART_MUTATIONS: list[tuple[str, RestartMutation]] = [
    ("the deliberate restart flushes nothing",
     on_restart(SIG_DELIBERATE, FLUSH_LINE, "")),
    ("the deliberate restart flushes after the chain persist",
     lambda mn: mutate_in(mutate_in(mn, SIG_DELIBERATE, FLUSH_LINE, ""), SIG_DELIBERATE,
                          r"(witness_persist_chain_state\(\);)", r"\1 flush_events_before_restart();")),
    ("the deliberate restart flushes after the MQTT disconnect",
     lambda mn: mutate_in(mutate_in(mn, SIG_DELIBERATE, FLUSH_LINE, ""), SIG_DELIBERATE,
                          r"(mqtt_disconnect\(\);)", r"\1 flush_events_before_restart();")),
    ("the deliberate restart flushes only once healthy",
     on_restart(SIG_DELIBERATE, r"(flush_events_before_restart\(\);)", r"if (g_boot_healthy) \1")),
    ("the deliberate restart flushes twice",
     on_restart(SIG_DELIBERATE, r"(flush_events_before_restart\(\);)", r"\1 \1")),
    ("setup's restart flushes nothing",
     on_restart(SIG_LOOP, r"\n[ \t]*flush_events_before_restart\(\);(\s*witness_persist_chain_state\(\);)",
                r"\1")),
    ("setup's restart flushes in a block of its own",
     on_restart(SIG_LOOP, r"(flush_events_before_restart\(\);)(\s*witness_persist_chain_state\(\);)",
                r"if (WiFi.status() == WL_CONNECTED) { \1 }\2")),
    ("setup's restart persists no chain head after the flush",
     on_restart(SIG_LOOP, r"(flush_events_before_restart\(\);)\s*witness_persist_chain_state\(\);",
                r"\1")),
    ("setup's restart persists the chain head before the flush",
     on_restart(SIG_LOOP, r"(flush_events_before_restart\(\);)(\s*)(witness_persist_chain_state\(\);)",
                r"\3\2\1")),
    ("setup's restart persists the chain head only once healthy",
     on_restart(SIG_LOOP, r"(flush_events_before_restart\(\);\s*)(witness_persist_chain_state\(\);)",
                r"\1if (g_boot_healthy) \2")),
    ("a new deep sleep in the loop flushes nothing",
     on_restart(SIG_LOOP, r"(boot_health_tick\(millis\(\)\);)",
                r"\1 if (g_boot_status.count > 9) lowpower_enter_deep_sleep();")),
    ("a sleep borrows the power policy's gate in another block",
     on_restart(SIG_LOOP, r"(boot_health_tick\(millis\(\)\);)",
                r"\1 if (policy_should_deep_sleep() && !power_is_charging()) { } { esp_deep_sleep_start(); }")),
    ("a new restart in the loop flushes nothing",
     on_restart(SIG_LOOP, r"(boot_health_tick\(millis\(\)\);)",
                r"\1 if (g_boot_status.count > 9) ESP.restart();")),
    ("the factory reset's restart moves into the loop",
     on_restart(SIG_LOOP, r"(boot_health_tick\(millis\(\)\);)",
                r"\1 if (g_reset_hold.released_stage == 3) { delay(2000); ESP.restart(); }")),
    ("the helper drains nothing",
     on_restart(SIG_FLUSH_HELPER, r"\(void\)csi_event_egress_flush_for_restart\([^;]*;", "")),
    ("the helper's budget is zero",
     on_restart(SIG_FLUSH_HELPER, r"kCsiEventEgressRestartBudgetMs", "0")),
    ("the helper's budget outlasts the watchdog",
     on_restart(SIG_FLUSH_HELPER, r"kCsiEventEgressRestartBudgetMs", "10000")),
    ("the helper skips the watchdog reset",
     on_restart(SIG_FLUSH_HELPER, r"esp_task_wdt_reset\(\);", "")),
    ("the helper drains only while the link is up",
     on_restart(SIG_FLUSH_HELPER, r"(\(void\)csi_event_egress_flush_for_restart\([^;]*;)",
                r"if (mqtt_connected()) \1")),
    ("the helper is compiled out on HA builds",
     on_restart(SIG_FLUSH_HELPER, r"(\(void\)csi_event_egress_flush_for_restart\([^;]*;)",
                "\n#if !FEATURE_HA_MQTT\n  \\1\n#endif\n")),
    ("the loop drains the egress for a restart on its own",
     on_restart(SIG_LOOP, r"(boot_health_tick\(millis\(\)\);)",
                r"\1 (void)csi_event_egress_flush_for_restart(kCsiEventEgressRestartBudgetMs);")),
]


def self_test_restart(main_src: str, others: dict[str, str]) -> list[str]:
    problems = []
    for name, mutate in RESTART_MUTATIONS:
        try:
            mn = mutate(main_src)
        except AnchorMissing as missing:
            problems.append(f"self-test: restart mutation '{name}' no longer applies "
                            f"(anchor {missing}) — the source changed shape; update this guard's "
                            "mutations with it")
            continue
        if mn == main_src:
            problems.append(f"self-test: restart mutation '{name}' changed nothing")
        elif not check_restart(mn, others):
            problems.append(f"self-test: the check did not bite on restart mutation '{name}'")
    return problems


QueueMutation = Callable[[str, str], "tuple[str, str]"]


def on_mqtt(sig: str, pat: str, repl: str) -> QueueMutation:
    return lambda m, h: (mutate_in(m, sig, pat, repl), h)


def on_queue(pat: str, repl: str) -> QueueMutation:
    return lambda m, h: (m, mutate_in(h, SIG_SHARED_ORDER, pat, repl))


QUEUE_JOIN = r"[ \t]*if\s*\(\s*link_up\s*&&\s*!q\.empty\(\)\s*\)\s*\{[^}]*\}\n"
QUEUE_MUTATIONS: list[tuple[str, QueueMutation]] = [
    # The order itself (also caught by test_mqtt_offline_queue and
    # test_canary_event_egress, which compile it).
    ("the shared order sends live while the outage still drains",
     on_queue(QUEUE_JOIN, "")),
    ("the shared order sends live before it joins the queue",
     on_queue(r"(" + QUEUE_JOIN + r")([ \t]*if\s*\(\s*link_up\s*&&\s*send\(\)\s*\)\s*return\s+true\s*;\n)",
              r"\2\1")),
    ("the shared order joins the queue only while the link is down",
     on_queue(r"if\s*\(\s*link_up\s*&&\s*!q\.empty\(\)\s*\)", "if (!link_up && !q.empty())")),
    ("the shared order joins the queue only when it is empty",
     on_queue(r"(if\s*\(\s*link_up\s*&&\s*)!(q\.empty\(\)\s*\))", r"\1\2")),
    ("the shared order sends live without asking the link",
     on_queue(r"if\s*\(\s*link_up\s*&&\s*send\(\)\s*\)", "if (send())")),
    # securacv_mqtt.cpp: the order is the one it runs.
    ("the MQTT layer's own order again, live first",
     on_mqtt(SIG_WRAPPER, r"return\s+mqtt_offline_queue::publish_or_queue\(.*\);",
             "if (payload == nullptr) return false;\n"
             "  if (s_mqtt.connected() && s_mqtt.publish(topic, payload, retained)) return true;\n"
             "  offline_queue_ensure();\n"
             "  return s_offline_q.push(kind, retained, payload);")),
    ("the MQTT layer hands the order a link that is never up",
     on_mqtt(SIG_WRAPPER, r"s_mqtt\.connected\(\)", "false")),
    ("the MQTT layer sends live ahead of the order",
     on_mqtt(SIG_WRAPPER, r"(return\s+mqtt_offline_queue::publish_or_queue\()",
             r"if (s_mqtt.connected() && s_mqtt.publish(topic, payload, retained)) return true; \1")),
    ("the MQTT layer queues past the storage hook",
     on_mqtt(SIG_WRAPPER, r"(return\s+mqtt_offline_queue::publish_or_queue\()",
             r"if (!s_mqtt.connected()) return s_offline_q.push(kind, retained, payload); \1")),
    ("the order's live send publishes nothing",
     on_mqtt(SIG_WRAPPER, r"return\s+s_mqtt\.publish\(topic,\s*payload,\s*retained\);", "return true;")),
    ("an event goes live past the queued records",
     on_mqtt(SIG_PUB_EVENT, r"(return\s+publish_or_queue\()",
             r"if (s_mqtt.publish(s_topic_events, json_payload, false)) return true;\n  \1")),
    ("a tamper alert goes live past the queued records",
     on_mqtt(SIG_PUB_TAMPER, r"(return\s+publish_or_queue\()",
             r"if (s_mqtt.publish(s_topic_tamper, json_payload, retained)) return true;\n  \1")),
    ("an event is queued as a tamper alert",
     on_mqtt(SIG_PUB_EVENT, r"mqtt_offline_queue::KIND_EVENT", "mqtt_offline_queue::KIND_TAMPER")),
]


def self_test_queue(mqtt_src: str, queue_src: str) -> list[str]:
    problems = []
    for name, mutate in QUEUE_MUTATIONS:
        try:
            m, h = mutate(mqtt_src, queue_src)
        except AnchorMissing as missing:
            problems.append(f"self-test: publish-order mutation '{name}' no longer applies "
                            f"(anchor {missing}) — the source changed shape; update this guard's "
                            "mutations with it")
            continue
        if (m, h) == (mqtt_src, queue_src):
            problems.append(f"self-test: publish-order mutation '{name}' changed nothing")
        elif not check_publish_order(m, h):
            problems.append(f"self-test: the check did not bite on publish-order mutation '{name}'")
    return problems


def canary_others() -> dict[str, str]:
    """Every other source file of the canary tree, by repo-relative path."""
    out = {}
    for d in CANARY_DIRS:
        for path in sorted((REPO / d).rglob("*")):
            if path.suffix not in (".cpp", ".h", ".c"):
                continue
            rel = path.relative_to(REPO).as_posix()
            if rel not in (MAIN_CPP, BRIDGE_CPP):
                out[rel] = path.read_text(encoding="utf-8", errors="replace")
    return out


def self_test(mqtt_src: str, egress_src: str) -> list[str]:
    problems = []
    for name, mutate in MUTATIONS:
        try:
            m, e = mutate(mqtt_src, egress_src)
        except AnchorMissing as missing:
            problems.append(f"self-test: mutation '{name}' no longer applies "
                            f"(anchor {missing}) — "
                            "the source changed shape; update this guard's mutations with it")
            continue
        if (m, e) == (mqtt_src, egress_src):
            problems.append(f"self-test: mutation '{name}' changed nothing")
        elif not check(m, e):
            problems.append(f"self-test: the check did not bite on mutation '{name}'")
    return problems


def main() -> int:
    mqtt_src = (REPO / MQTT_CPP).read_text(encoding="utf-8")
    egress_src = (REPO / EGRESS_CPP).read_text(encoding="utf-8")
    main_src = (REPO / MAIN_CPP).read_text(encoding="utf-8")
    bridge_src = (REPO / BRIDGE_CPP).read_text(encoding="utf-8")
    queue_src = (REPO / QUEUE_H).read_text(encoding="utf-8")
    others = canary_others()
    errors = (check(mqtt_src, egress_src) + check_boot(main_src, bridge_src, others)
              + check_publish_order(mqtt_src, queue_src) + check_restart(main_src, others))
    for err in errors:
        print(f"::error::{err}")
    problems = (self_test(mqtt_src, egress_src) + self_test_boot(main_src, bridge_src, others)
                + self_test_queue(mqtt_src, queue_src) + self_test_restart(main_src, others))
    for problem in problems:
        print(f"::error::{problem}")
    if errors or problems:
        return 1
    print(f"Event egress order holds: the live publish waits for the offline queue, and a "
          f"new record joins the queue's back while it drains (one shared order, run by both "
          f"queued surfaces); the planner's sends never buffer, the tamper bridge goes first, "
          f"the planner gets the id floor and the broker-change epoch; the modules register "
          f"and run their boot init after the floor and before the first tick; every planned "
          f"restart or sleep commits the open bundles, drains the egress and persists the chain "
          f"first, or is a reset, safe mode or the power policy's sleep "
          f"({len(MUTATIONS) + len(BOOT_MUTATIONS) + len(QUEUE_MUTATIONS) + len(RESTART_MUTATIONS)}"
          f" mutations refused).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
