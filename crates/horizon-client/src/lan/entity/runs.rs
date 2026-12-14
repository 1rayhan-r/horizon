//! The send pass in two steps (what each entity sends, then what each client is given), and the
//! tick's changes given as ranges of bounded shared chunks (`Body::Run`) instead of a body for
//! each packet: a client tracking consecutive entities is queued one run per chunk it spans,
//! in the entities' order, as it was queued a body for each packet.

use super::*;
use crate::lan::Body;
use crate::lan::body::{Run, RunBuf, RunBuilder, RunMark};
use std::sync::Arc;

impl Entities {
    /// Whether the tick's changes go out as ranges of shared chunks.
    pub(super) fn send_runs(&self) -> bool {
        #[cfg(test)]
        {
            !self.runs_off
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    /// [`Self::send_two_phase`] on several threads, a body for each packet (the send benchmark).
    #[cfg(test)]
    pub(super) fn send_on_threads(
        &mut self,
        entities: &[&EntityState],
        riding: &Riding,
        viewers: &mut [Viewer],
        active: &[usize],
    ) {
        self.send_two_phase(entities, riding, viewers, active, true, false);
    }

    /// `parallel`: on several threads. `runs`: what a client tracks of the tick's changes is
    /// given as ranges of shared chunks built once for all (`Body::Run`, bounded by
    /// `body::RUN_MAX_BYTES` a chunk), not one body for each packet.
    pub(super) fn send_two_phase(
        &mut self,
        entities: &[&EntityState],
        riding: &Riding,
        viewers: &mut [Viewer],
        active: &[usize],
        parallel: bool,
        runs: bool,
    ) {
        let Self {
            states,
            pairs,
            is_moved,
            synced: synced_ranges,
            flags,
            needs_scratch,
            made_scratch,
            ..
        } = self;
        // Who wants what, from the flags: an entity some client tracks (or sees, for its
        // pairing and synced first changes) is encoded; one nobody wants only has its
        // state advanced in phase one. And a builder is built only when a client of its
        // kind is being sent to. Both answers are usually found at the first viewer, so
        // the flags are not read past it.
        let any_horizon = viewers.iter().any(|v| v.horizon);
        let any_vanilla = viewers.iter().any(|v| !v.horizon);
        needs_scratch.clear();
        needs_scratch.resize(active.len(), (false, false));
        for (slot, &index) in active.iter().enumerate() {
            let (mut tracked, mut sees) = (false, false);
            for viewer in flags.iter() {
                let flag = viewer.get(index).copied().unwrap_or(0);
                tracked |= flag & TRACKS != 0;
                sees |= flag & SEES != 0;
                if tracked && sees {
                    break;
                }
            }
            needs_scratch[slot] = (tracked, sees);
        }
        // One part per active entity, in `active`'s order, reused from the last tick:
        // only the first `active.len()` are this tick's, the rest keep their buffers.
        let mut made = std::mem::take(made_scratch);
        made.resize_with(active.len(), Made::default);
        for (slot, (m, &index)) in made[..active.len()].iter_mut().zip(active).enumerate() {
            m.index = index;
            m.changes.all.clear();
            m.changes.vanilla = None;
            m.has_pairing = false;
            m.pair_tracked = None;
            m.synced = false;
            m.tracked = needs_scratch[slot].0;
            m.sees = needs_scratch[slot].1;
            m.span = [(RunMark::default(), RunMark::default()); 2];
        }
        let (pairs, is_moved, synced_ranges) = (&*pairs, &*is_moved, &*synced_ranges);
        let lanes = crate::parallel::worker_lanes();
        if parallel {
            // The states apart, each with its part: gathered by slot, as drawing them
            // apart needs them sorted into the slots' order.
            struct Held<'s> {
                state: &'s mut ServerEntity,
                made: &'s mut Made,
            }
            let mut held: Vec<Held> = states
                .of_indices_mut(active)
                .into_iter()
                .zip(made[..active.len()].iter_mut())
                .map(|(state, made)| Held { state, made })
                .collect();
            crate::parallel::par_chunks_mut_on(&mut held, 64, lanes, |part| {
                let mut packets = Vec::new();
                for h in part {
                    fill_made(
                        h.state,
                        entities[h.made.index],
                        riding,
                        is_moved[h.made.index],
                        pairs[h.made.index],
                        synced_ranges,
                        &mut packets,
                        h.made,
                    );
                }
            });
        } else {
            // One after the other, each state taken from the tick's order as it comes:
            // no gathering of them apart to sort.
            let mut packets = Vec::new();
            for m in made[..active.len()].iter_mut() {
                let s = states.at_mut(states.slot_of_index(m.index));
                fill_made(
                    s,
                    entities[m.index],
                    riding,
                    is_moved[m.index],
                    pairs[m.index],
                    synced_ranges,
                    &mut packets,
                    m,
                );
            }
        }
        // Nothing to send and nobody to pair with: those parts move past the tick's
        // changes, in place, so the passes below (one per client) do not visit them.
        // Their buffers stay in the scratch for a tick that sends through them again.
        let mut live = 0;
        for r in 0..active.len() {
            if !made[r].changes.all.is_empty() || made[r].has_pairing {
                if live != r {
                    made.swap(live, r);
                }
                live += 1;
            }
        }
        // The tick's changes back to back, once for the clients of Horizon and once for the
        // others, in bounded shared chunks, and where each entity's are (a span's marks).
        let mut builders = (RunBuilder::default(), RunBuilder::default());
        if runs {
            for m in &mut made[..live] {
                let (a, v) = (builders.0.mark(), builders.1.mark());
                if any_horizon {
                    for b in &m.changes.all {
                        builders.0.push(b);
                    }
                }
                if any_vanilla {
                    for b in m.changes.vanilla.as_ref().unwrap_or(&m.changes.all) {
                        builders.1.push(b);
                    }
                }
                m.span = [(a, builders.0.mark()), (v, builders.1.mark())];
            }
        }
        let buffers = (builders.0.finish(), builders.1.finish());
        let made_now: &[Made] = &made[..live];
        let mut clients: Vec<(&mut Viewer, &Vec<u8>)> = viewers.iter_mut().zip(&*flags).collect();
        let phase_two = |part: &mut [(&mut Viewer, &Vec<u8>)]| {
            for (v, flags) in part {
                let out_start = v.out.len();
                for m in made_now {
                    let f = flags[m.index];
                    if f & TRACKS != 0 {
                        if runs && v.sources.is_none() {
                            let buffers = if v.horizon { &buffers.0 } else { &buffers.1 };
                            let (from, to) = if v.horizon { m.span[0] } else { m.span[1] };
                            for chunk in from.chunk..=to.chunk {
                                let (lo, hi) = (
                                    if chunk == from.chunk { from.packet } else { 0 },
                                    if chunk == to.chunk {
                                        to.packet
                                    } else {
                                        buffers.get(chunk).map_or(0, |b| b.mark())
                                    },
                                );
                                if lo >= hi {
                                    continue;
                                }
                                let Some(buf) = buffers.get(chunk) else {
                                    continue;
                                };
                                let joined = match v.out.last_mut() {
                                    Some(Body::Run(last)) => last.extend(buf, lo, hi),
                                    _ => false,
                                };
                                if !joined {
                                    v.out.push(Run::new(buf, lo, hi).into_body());
                                }
                            }
                        } else {
                            v.out.extend(m.changes.to(v).iter().cloned());
                        }
                    } else if f & SEES != 0 && m.has_pairing {
                        let pairing = m.pairing.as_ref().expect("a pairing was built");
                        v.out.extend(pairing.to(v).iter().cloned());
                        if m.synced {
                            v.out.extend(m.changes.to(v).iter().cloned());
                        }
                        let id = entities[m.index].id;
                        let tracked =
                            m.pair_tracked.as_ref().expect("a pairing carries its tracked");
                        if v.tracker.seen.insert(id, Arc::clone(tracked)).is_none() {
                            v.tracker.events.push(TrackEvent {
                                start: true,
                                entity: id,
                                tracked: Arc::clone(tracked),
                            });
                        }
                    }
                }
                if runs && v.sources.is_none() {
                    // Only this client's last run into each chunk pays for the whole
                    // chunk; its earlier runs into it pay for their range only, so
                    // scattered tracking is not charged per run. Frames drop in order:
                    // the last run is dropped last, which keeps the chunk charged
                    // while any run into it is queued (see `RunBuf`).
                    let mut paid: Vec<*const RunBuf> = Vec::new();
                    for body in v.out[out_start..].iter_mut().rev() {
                        if let Body::Run(run) = body {
                            let buf = Arc::as_ptr(run.parts().0);
                            if paid.contains(&buf) {
                                run.set_charges_buffer(false);
                            } else {
                                paid.push(buf);
                            }
                        }
                    }
                }
            }
        };
        if parallel {
            crate::parallel::par_chunks_mut_on(&mut clients, 4, lanes, phase_two);
        } else {
            phase_two(&mut clients);
        }
        *made_scratch = made;
    }
}

/// One entity's part of the send pass's first phase: its state advanced as
/// `ServerEntity.sendChanges` advances it, and the packets that gives encoded into
/// `m` for the clients that want them (tracking ones, and seeing ones for a pairing
/// and a synced entity's first changes).
fn fill_made(
    s: &mut ServerEntity,
    e: &EntityState,
    riding: &Riding,
    moved: bool,
    pair: bool,
    synced_ranges: &[(i32, i32)],
    packets: &mut Vec<play::Clientbound>,
    m: &mut Made,
) {
    packets.clear();
    // As in `send_in_order`: paired as it joined, its first changes go out with
    // the pairing; an idle one sends only its leash.
    m.synced = s.added
        && e.kind != "minecraft:player"
        && !s.arrow
        && synced_ranges
            .iter()
            .any(|&(after, through)| e.id > after && e.id <= through);
    if !s.added || m.synced {
        if e.idle && !moved && !e.needs_sync {
            s.send_leash(e, packets);
        } else {
            s.send_changes(e, riding, packets);
        }
    }
    s.added = false;
    // The state advanced above whatever anybody is sent; the packets are
    // encoded only for a client that gets them (tracking, or seeing a
    // synced entity's first changes).
    if m.tracked || (m.sees && m.synced) {
        m.changes.encode(packets);
    }
    if m.sees && pair && !e.bare && let Some(kind) = s.kind {
        packets.clear();
        s.pairing(e, kind, riding, packets);
        // The bodies from the last tick this part paired are reused, as the changes' are.
        m.pairing
            .get_or_insert_with(Bodies::default)
            .encode(packets);
        m.has_pairing = true;
        m.pair_tracked = Some(Arc::clone(&s.tracked));
    }
}
