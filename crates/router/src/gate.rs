//! On a server of one's own: how many requests a copy of an app works on at once, and the line of
//! those that wait for it.
//!
//! A Node or Python program takes every request it's given, and when they ask for more than its
//! processor can do, it does a little of each: all of them get slow together, visitors leave, and
//! what they left behind is still computed. So the router looks how much of a processor each copy
//! uses and would use (`boxes::Cpu`). While that's less than all of it, a copy gets every request
//! there is, however many wait in it for a database or a friend's API. (When many come at once to
//! one that had little to do, it gets `FIRST` of them until the next look shows what they take.)
//! Once it's all, the copy gets as many at a time as it answers in half a second, and the others stay
//! with the router: they go to another copy, to the app's other address (`overflow.rs`), or stand in line, first come
//! first served, and hear that the site is busy when that takes too long.
//!
//! Only requests that haven't begun to be answered count. An open stream or a WebSocket takes no
//! place. A request that the copy itself makes to its app is let in at any time: one that has a place
//! waits for it, and in line it would wait for that one (`Pool::is_own`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

/// From how much of a processor on a copy has no time left, in thousandths, and below how much it
/// surely has.
const FULL: u64 = 900;
const EASY: u64 = 700;
/// So many looks in a row it must have been full, with more requests than it may have then: an app's
/// first pages after its start, or one large page, take all of a processor for a moment too.
const LOOKS: u32 = 3;
/// How much work a full copy has at hand, in seconds of what it answers: enough to never stand still.
const AHEAD: f64 = 0.5;
const LEAST: usize = 4;
/// How many a copy gets at once whose requests aren't known: it just started, or was asked for little
/// lately. All others follow as soon as a look finds that it has time.
const FIRST: usize = 32;
/// What an app had at once in quiet times is remembered so long, once or twice.
const USUAL_FOR: Duration = Duration::from_secs(300);
/// It gets all requests again once nobody had to wait for so long.
const CALM_FOR: Duration = Duration::from_secs(10);
/// Beyond this many in line, others hear at once that the site is busy.
const LONGEST: usize = 1000;

/// One copy's.
pub struct Gate {
    /// Requests it has and hasn't begun to answer.
    at_work: AtomicUsize,
    /// How many it may have; `usize::MAX` while it isn't full, unless it's `new_to_it`.
    most: AtomicUsize,
    /// Nobody knows yet what so many requests at once take (`FIRST`).
    new_to_it: AtomicBool,
    /// Those it began to answer since the last look, and whether one had to stay outside, and since
    /// when.
    answered: AtomicU64,
    refused: AtomicBool,
    refused_at: Mutex<Instant>,
    seen: Mutex<Seen>,
}

struct Seen {
    /// Answers begun a second, lately.
    rate: f64,
    full_looks: u32,
    /// The most requests at once while it had time, in this while and the one before.
    usual: (usize, usize, Instant),
    /// How many it had at the last look.
    work: usize,
    /// Since when nobody had to stay outside; while it gets all requests, since when they're few.
    calm: Instant,
}

impl Gate {
    fn new(now: Instant) -> Self {
        Self {
            at_work: AtomicUsize::new(0),
            most: AtomicUsize::new(FIRST),
            new_to_it: AtomicBool::new(true),
            answered: AtomicU64::new(0),
            refused: AtomicBool::new(false),
            refused_at: Mutex::new(now),
            seen: Mutex::new(Seen { rate: 0.0, full_looks: 0, usual: (0, 0, now), work: 0, calm: now }),
        }
    }

    /// One of a copy that nobody looks at, or that has shown that it has time.
    pub fn wide(now: Instant) -> Self {
        let gate = Self::new(now);
        gate.most.store(usize::MAX, Ordering::Relaxed);
        gate.new_to_it.store(false, Ordering::Relaxed);
        gate
    }

    /// A new copy's, next to those that `others` are of. While one of them is full, it doesn't get
    /// all who stand in line at once, but as many as that one does: more as soon as it has time.
    pub fn beside<'a>(others: impl Iterator<Item = &'a Gate>, now: Instant) -> Self {
        let gate = Self::new(now);
        if let Some(most) = others.filter(|g| g.full()).map(|g| g.most.load(Ordering::Relaxed)).max() {
            gate.most.store(most, Ordering::Relaxed);
            gate.new_to_it.store(false, Ordering::Relaxed);
        }
        gate
    }

    /// Whether it may be given one more; if not, that's remembered.
    pub fn open(&self) -> bool {
        let open = self.at_work.load(Ordering::Relaxed) < self.most.load(Ordering::Relaxed);
        if !open && !self.refused.swap(true, Ordering::Relaxed) {
            *self.refused_at.lock().unwrap() = Instant::now();
        }
        open
    }

    /// Whether it's given only so many.
    pub fn held(&self) -> bool {
        self.most.load(Ordering::Relaxed) != usize::MAX
    }

    /// Whether that's because its processor has no time for more.
    fn full(&self) -> bool {
        self.held() && !self.new_to_it.load(Ordering::Relaxed)
    }

    /// How many more it may be given.
    fn places(&self) -> usize {
        self.most.load(Ordering::Relaxed).saturating_sub(self.at_work.load(Ordering::Relaxed))
    }

    /// As if its processor had no time for more than `most`.
    #[cfg(test)]
    pub fn hold(&self, most: usize) {
        self.most.store(most, Ordering::Relaxed);
        self.new_to_it.store(false, Ordering::Relaxed);
    }

    /// `load` thousandths of a processor were or would have been used in the `past` since the last
    /// look, and others stand in line for it. Returns whether it's held now and wasn't before.
    pub fn look(&self, load: u64, line: bool, past: Duration, now: Instant) -> bool {
        let work = self.at_work.load(Ordering::Relaxed);
        let most = self.most.load(Ordering::Relaxed);
        let mut seen = self.seen.lock().unwrap();
        let rate = self.answered.swap(0, Ordering::Relaxed) as f64 / past.as_secs_f64().max(0.001);
        seen.rate = if seen.rate == 0.0 { rate } else { seen.rate * 0.7 + rate * 0.3 };
        if now - seen.usual.2 >= USUAL_FOR {
            seen.usual = (0, seen.usual.0, now);
        }
        // Those that only just came haven't shown yet how much they take.
        let stayed = work.min(std::mem::replace(&mut seen.work, work));
        if load < EASY {
            seen.usual.0 = seen.usual.0.max(stayed);
        }
        let usual = seen.usual.0.max(seen.usual.1);
        let ahead = LEAST.max(usual).max((seen.rate * AHEAD) as usize);
        if self.new_to_it.load(Ordering::Relaxed) {
            let refused = self.refused.swap(false, Ordering::Relaxed);
            if !(refused || line) {
                return false;
            }
            // They came while this look lasted, and it may have had no time since: the next one shows it.
            let rush = if refused { now.saturating_duration_since(*self.refused_at.lock().unwrap()).min(past) } else { past };
            if load < FULL && load as f64 >= FULL as f64 * rush.as_secs_f64() / past.as_secs_f64().max(0.001) {
                return false;
            }
            self.new_to_it.store(false, Ordering::Relaxed);
            (seen.full_looks, seen.calm) = (0, now);
            if load < FULL {
                self.most.store(usize::MAX, Ordering::Relaxed);
            }
            return load >= FULL;
        }
        if most == usize::MAX {
            if work > FIRST / 2 {
                seen.calm = now;
            } else if now - seen.calm >= CALM_FOR {
                self.most.store(FIRST.max(usual.saturating_mul(2)), Ordering::Relaxed);
                self.new_to_it.store(true, Ordering::Relaxed);
                return false;
            }
            seen.full_looks = if load >= FULL && work > ahead { seen.full_looks + 1 } else { 0 };
            if seen.full_looks < LOOKS {
                return false;
            }
            seen.full_looks = 0;
            seen.calm = now;
            self.most.store(ahead, Ordering::Relaxed);
            return true;
        }
        let refused = self.refused.swap(false, Ordering::Relaxed) || line;
        if refused {
            seen.calm = now;
        }
        let next = match load >= FULL {
            true => (most + ahead).div_ceil(2),
            // Its requests wait for something else, for the most part.
            false if refused && load < EASY / 2 => most.saturating_mul(2),
            // It stood still at times: it needs more at hand.
            false if refused => most + (most / 4).max(1),
            false => most,
        };
        let calm = now - seen.calm >= CALM_FOR;
        if calm {
            seen.calm = now;
        }
        self.most.store(if calm { usize::MAX } else { next }, Ordering::Relaxed);
        false
    }
}

/// A request's place in a copy, until the copy begins to answer it or loses it.
pub struct Place {
    gate: Arc<Gate>,
    line: Arc<Line>,
    answered: bool,
}

impl Place {
    pub fn take(gate: Arc<Gate>, line: Arc<Line>) -> Self {
        gate.at_work.fetch_add(1, Ordering::Relaxed);
        Self { gate, line, answered: false }
    }

    pub fn answered(mut self) {
        self.answered = true;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.gate.at_work.fetch_sub(1, Ordering::Relaxed);
        if self.answered {
            self.gate.answered.fetch_add(1, Ordering::Relaxed);
        }
        if self.gate.held() {
            self.line.call(1);
        }
    }
}

/// The requests that no copy of an app has a place for.
#[derive(Default)]
pub struct Line {
    waiting: Mutex<VecDeque<oneshot::Sender<()>>>,
}

impl Line {
    /// Stand in line: at its end, or first in it when called already and somebody else took the
    /// place. None if it's too long.
    pub fn stand(&self, called: bool) -> Option<oneshot::Receiver<()>> {
        let mut waiting = self.waiting.lock().unwrap();
        if !called && waiting.len() >= LONGEST {
            // Those who left still stand in it.
            waiting.retain(|w| !w.is_closed());
            if waiting.len() >= LONGEST {
                return None;
            }
        }
        let (call, turn) = oneshot::channel();
        if called { waiting.push_front(call) } else { waiting.push_back(call) }
        Some(turn)
    }

    /// Call the first `places` that still wait.
    pub fn call(&self, mut places: usize) {
        let mut waiting = self.waiting.lock().unwrap();
        while places > 0
            && let Some(first) = waiting.pop_front()
        {
            places -= usize::from(first.send(()).is_ok());
        }
    }

    /// Call as many as `gates` have places for.
    pub fn call_in<'a>(&self, gates: impl Iterator<Item = &'a Gate>) {
        if !self.is_empty() {
            self.call(gates.fold(0, |all: usize, gate| all.saturating_add(gate.places())));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOK: Duration = Duration::from_millis(500);

    /// A program that takes a hundredth of a second of a processor for each request, and more
    /// requests than it can answer.
    #[test]
    fn a_full_copy_gets_what_it_answers_in_half_a_second() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::new(now));
        let mut inside: VecDeque<Place> = VecDeque::new();
        let mut held_at = None;
        for look in 0..40 {
            // 200 a second come, 100 a second are answered.
            for step in 0..100 {
                if gate.open() {
                    inside.push_back(Place::take(gate.clone(), line.clone()));
                }
                if step % 2 == 0
                    && let Some(place) = inside.pop_front()
                {
                    place.answered();
                }
            }
            now += LOOK;
            if gate.look(1000, false, LOOK, now) {
                held_at = Some(look);
            }
        }
        // More came than it gets at first, and its processor was full then.
        assert_eq!(held_at, Some(0));
        assert!((45..=55).contains(&inside.len()), "{}", inside.len());
        // The rush is over.
        for _ in 0..=20 {
            inside.pop_front();
            now += LOOK;
            gate.look(300, false, LOOK, now);
        }
        assert!(!gate.held());
    }

    #[test]
    fn requests_that_wait_for_something_else_are_no_work() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::new(now));
        // 200 come to wait for a slow API: the first few show that the processor has nothing to do.
        let mut waiting: Vec<Place> = std::iter::from_fn(|| gate.open().then(|| Place::take(gate.clone(), line.clone()))).collect();
        assert_eq!(waiting.len(), FIRST);
        now += LOOK;
        assert!(!gate.look(100, true, LOOK, now) && gate.open() && !gate.held());
        waiting.extend((waiting.len()..200).map(|_| Place::take(gate.clone(), line.clone())));
        for _ in 0..10 {
            now += LOOK;
            assert!(!gate.look(100, false, LOOK, now) && gate.open());
        }
        // Then something else takes all of it for a while: they are its usual.
        for _ in 0..10 {
            now += LOOK;
            gate.look(1000, false, LOOK, now);
        }
        assert!(gate.open());
        // Once there's little to do, it's as new to it as before, but for what's usual.
        drop(waiting);
        for _ in 0..=20 {
            now += LOOK;
            gate.look(10, false, LOOK, now);
        }
        assert_eq!(gate.places(), 400);
    }

    #[test]
    fn a_rush_on_a_cold_copy_is_held_from_the_first_look() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::new(now));
        let places: Vec<Place> = std::iter::from_fn(|| gate.open().then(|| Place::take(gate.clone(), line.clone()))).collect();
        assert_eq!(places.len(), FIRST);
        now += LOOK;
        assert!(gate.look(1000, true, LOOK, now) && gate.held());
        // They answer slowly: it gets fewer. It was only its start that took so much: many more.
        gate.look(1000, true, LOOK, now + LOOK);
        assert_eq!(gate.most.load(Ordering::Relaxed), (FIRST + LEAST) / 2);
        gate.look(100, true, LOOK, now + 2 * LOOK);
        assert_eq!(gate.most.load(Ordering::Relaxed), FIRST + LEAST);
        // Few at once are nobody's rush.
        let quiet = Gate::new(now);
        assert!(!quiet.look(1000, false, LOOK, now) && quiet.open());
    }

    #[test]
    fn a_rush_that_began_during_a_look_shows_at_the_next() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let rush = || {
            let gate = Arc::new(Gate::new(now));
            let places: Vec<Place> = std::iter::from_fn(|| gate.open().then(|| Place::take(gate.clone(), line.clone()))).collect();
            // The app was up and had nothing to do for the first 0.4 s.
            *gate.refused_at.lock().unwrap() = now + LOOK * 4 / 5;
            (gate, places)
        };
        let ((full, _full), (easy, _easy)) = (rush(), rush());
        now += LOOK;
        assert!(!full.look(250, true, LOOK, now) && full.places() == 0 && full.held());
        assert!(!easy.look(50, true, LOOK, now) && !easy.held(), "it had time while they were there");
        assert!(full.look(1000, true, LOOK, now + LOOK));
    }

    #[test]
    fn a_copy_that_stands_still_at_times_gets_more() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::wide(now));
        let places: Vec<Place> = (0..20).map(|_| Place::take(gate.clone(), line.clone())).collect();
        for _ in 0..3 {
            now += LOOK;
            gate.look(1000, false, LOOK, now);
        }
        assert!(gate.held() && !gate.open());
        drop(places);
        let _places: Vec<Place> = std::iter::from_fn(|| gate.open().then(|| Place::take(gate.clone(), line.clone()))).collect();
        assert_eq!(gate.at_work.load(Ordering::Relaxed), 4);
        now += LOOK;
        gate.look(600, false, LOOK, now);
        assert_eq!(gate.places(), 1);
    }

    #[test]
    fn many_at_once_are_not_its_usual() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::wide(now));
        // They came a moment before the look, so the processor had nothing to do for most of it.
        let _places: Vec<Place> = (0..40).map(|_| Place::take(gate.clone(), line.clone())).collect();
        now += LOOK;
        gate.look(200, false, LOOK, now);
        for _ in 0..LOOKS {
            now += LOOK;
            gate.look(1000, false, LOOK, now);
        }
        assert!(gate.held() && !gate.open());
        assert_eq!(gate.most.load(Ordering::Relaxed), LEAST);
    }

    #[test]
    fn a_line_keeps_it_from_getting_all_again() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let gate = Arc::new(Gate::new(now));
        let _places: Vec<Place> = (0..20).map(|_| Place::take(gate.clone(), line.clone())).collect();
        for _ in 0..60 {
            now += LOOK;
            // Those who come go to the end of the line, and ask for no place.
            gate.look(1000, gate.held(), LOOK, now);
        }
        assert!(gate.held());
        for _ in 0..=20 {
            now += LOOK;
            gate.look(1000, false, LOOK, now);
        }
        assert!(!gate.held());
    }

    #[test]
    fn a_second_copy_is_not_given_the_whole_line() {
        let (mut now, line) = (Instant::now(), Arc::new(Line::default()));
        let (easy, full) = (Gate::wide(now), Gate::wide(now));
        assert_eq!(Gate::beside([&easy].into_iter(), now).places(), FIRST);
        full.hold(6);
        let second = Arc::new(Gate::beside([&easy, &full].into_iter(), now));
        assert_eq!(second.places(), 6);
        // It answers them with time to spare: a fourth more at each look, while others stand in line.
        let _places: Vec<Place> = (0..6).map(|_| Place::take(second.clone(), line.clone())).collect();
        for _ in 0..4 {
            now += LOOK;
            second.look(500, true, LOOK, now);
        }
        assert_eq!(second.most.load(Ordering::Relaxed), 6 + 1 + 1 + 2 + 2);
    }

    #[tokio::test]
    async fn the_first_in_line_is_the_first_called() {
        let line = Line::default();
        let (gone, mut second, mut third) = (line.stand(false).unwrap(), line.stand(false).unwrap(), line.stand(false).unwrap());
        drop(gone);
        line.call(1);
        assert!(second.try_recv().is_ok() && third.try_recv().is_err());
        // Somebody took its place: it's first again.
        let mut again = line.stand(true).unwrap();
        line.call(1);
        assert!(again.try_recv().is_ok() && third.try_recv().is_err());
        line.call(5);
        assert!(third.try_recv().is_ok() && line.is_empty());
    }
}
