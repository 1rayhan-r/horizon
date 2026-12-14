# Parallel `creature_loop`: status, ceiling and what a safe subset needs

Tracks [#23887](https://github.com/horizon-rust/horizon/issues/23887). Design of the island scheme:
[#14457](https://github.com/horizon-rust/horizon/issues/14457) and [mob-islands.md](mob-islands.md). Nothing here changes
code; it is the review and the measurement. **Not ready to enable.**

## Status of the existing code

- `mob_islands.rs`, `mob_group.rs` and `prep.rs` compile with `--features upstream-parallel-mobs` (checked on main
  `0e83be024f`), but every item in them is reported as never used. `borrowed_tick` (the serial loop) does not call them.
  `HORIZON_PARALLEL_TICK` therefore parallelises mobs in no build.
- The loop they replace has since become a resumable machine: consumption pauses (`resume_after_consumption`), per-entity
  `Pre`/`Post` hooks, `tick_template`, `section_yield` with live section tables, and rider retries all return to the game
  between turns. The islands code has no equivalent, so reconnecting it is a redesign of the loop's boundary, not a
  call-site change. Also open from #18420: the mob world holds non-`Send`/`Sync` fields, and the deferred typed mod hooks
  are gone.

## What a mob turn touches (why islands are the right unit)

| State | Read | Written | Order observable? |
|---|---|---|---|
| Blocks | yes | no (events applied after the loop) | no |
| Own mob, own `EntityRandom` | yes | yes | no (per entity) |
| Other mobs | snapshot `Seen`, by id, near query | pushes, brain events by id | yes: later mobs see earlier mobs' turn |
| Level random (`LevelRandom`) | rarely | rarely | yes (draw order) |
| Packet queues / events | no | per-mob ranges | yes, merged in list order |
| Spawn caps | counted outside the loop | no | not in this phase |

Mobs that cannot reach each other this tick (read box, movement envelope, ids held, villages, raids) are independent and
can tick on separate threads with a list-order merge; this is the #14457 plan and I found no hole in it. The level random is
handled by `OrderedDraws` (first draw of an item waits for earlier items).

## Measurement (testbox, 16 vCPU shared VM, release build, 10 `walk` bots, 120 s window after 60 s warmup)

A temporary probe (not in this PR) timed each mob turn, noted when the turn first and last touched the level random, and
replayed the token rule of `OrderedDraws` with unlimited lanes. 3811 ticks, per tick on average:

| | value |
|---|---|
| `creature_loop` wall time | 2468 µs |
| sum of mob turns | 1841 µs (74.6 %) |
| outside the turns (prepare, between-turn bookkeeping, merge) | 627 µs (25.4 %) |
| mobs ticked | 140 |
| mob turns that touched the level random | 0.2 (2.7 calls) |
| `EntityRandom` calls | 507 |
| critical path of the ordered level-random draws, unlimited lanes | 169 µs |

Findings:

1. **The level RNG is not the obstacle.** Almost no mob turn draws from it, so `OrderedDraws` costs next to nothing; ordered
   draws alone would allow about 10x on the turns. Per-entity randoms are private to each mob.
2. **Ceiling.** 74.6 % of the loop is mob turns. By Amdahl, with perfect balance, 4 lanes give at most 2.2x on the loop
   (about 1.3 ms saved), 8 lanes 2.9x, 16 lanes 3.2x, before per-tick thread spawn/join and merge cost, which the 627 µs
   serial part would grow by. Of the turn time, skeleton, zombie, creeper, pig, bat and axolotl are 1.3 ms of 1.84 ms.
3. **Islands collapse in this benchmark.** Ten bots start together, so with the planner's reach a proxy (mobs closer than
   96 blocks join) gives one island holding 100 % of turn time: the plan would fall back to serial (`> ¾ in one island`).
   Gain exists only where players are spread out (real servers), so the benchmark cannot show it without spread-out bots.
4. The measured creature_loop is only part of an 18 ms MSPT in this chunk-generating benchmark, so even the 16-lane ceiling
   is about 1.7 ms of the tick.

## Safe subset and what is missing

The deterministic design (islands + ordered level draws + list-order merge) is sound. What is not done, and why this is a
draft with no code:

1. Reconnect it to the resumable loop (pauses, `Pre`/`Post` hooks, section yields) or make those serial fallbacks for the
   tick; each fallback must have a production-path test.
2. Decide the Send/Sync and deferred-hook shape (#18420, groups 1-2), owned by the mod API owners.
3. Reproduce serial == grouped over N ticks, with thread count varied, on a spread-out world; then measure base vs branch
   with bots spread apart (`--behaviour explore`), not the clustered walk bots.
4. Cut the serial 627 µs (prepare and bookkeeping): it limits every lane count, so PRs like #23784, #23817 and #23819
   raise the ceiling more cheaply than threads do.

Recommendation: land the cheaper per-mob work first; revisit threads only if spread-out servers still show a `creature_loop`
over about 5 ms, and then as the #14457 plan behind the resumable loop.
