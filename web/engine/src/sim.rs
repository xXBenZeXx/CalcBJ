//! Shoe simulator (C#: Simulator.cs). A worker's cards depend only on its seed (they are the ones the C# version
//! dealt), so a single-threaded run gives the same tallies every time.

use crate::ca::flag;
use crate::num::{dmax, round_even_i32};
use crate::strategy::{BIN_MAX, BIN_MIN, CELLS_PER_BIN, NUM_BINS, PlayTable, hard_cell, pair_cell, soft_cell};
use crate::types::{CountMetric, CountSystem, DeckEstimation, HoleCardRule, Rules, SurrenderRule, TcRounding};

/// Rounds a simulation thread takes at a time.
pub const CHUNK: i64 = 250_000;
/// Rounds per call of the dealing loop, see [`SimWorker::run`].
const BLOCK: i64 = 1_000;

/// Per-count-bin results of a simulation. Results are stored in twentieths of a unit so they stay exact.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize), serde(rename_all = "camelCase", default))]
pub struct SimData {
    pub bin_min: i32,
    pub num_bins: usize,
    pub spots: i32,
    pub n: Vec<i64>,
    pub sa: Vec<i64>,
    pub qa: Vec<i64>,
    pub sb: Vec<i64>,
    pub qb: Vec<i64>,
    pub ab: Vec<i64>,
    pub rounds: i64,
    pub shoes: i64,
    pub emergency: i64,
    pub seconds: f64,
    pub threads: i32,
    pub seed: u64,
    pub key: String,
    pub rules_text: String,
    pub count_text: String,
    pub strategy_text: String,
    pub metric: CountMetric,
    pub basic_ev: f64,
    /// When the results were produced, in milliseconds since 1970 (set by the caller).
    pub created: f64,
}

impl Default for SimData {
    fn default() -> Self {
        SimData::create(1)
    }
}

impl SimData {
    pub fn create(spots: i32) -> SimData {
        SimData {
            bin_min: BIN_MIN,
            num_bins: NUM_BINS,
            spots,
            n: vec![0; NUM_BINS],
            sa: vec![0; NUM_BINS],
            qa: vec![0; NUM_BINS],
            sb: vec![0; NUM_BINS],
            qb: vec![0; NUM_BINS],
            ab: vec![0; NUM_BINS],
            rounds: 0,
            shoes: 0,
            emergency: 0,
            seconds: 0.0,
            threads: 0,
            seed: 0,
            key: String::new(),
            rules_text: String::new(),
            count_text: String::new(),
            strategy_text: String::new(),
            metric: CountMetric::TrueCount,
            basic_ev: 0.0,
            created: 0.0,
        }
    }

    /// Combines two independent runs of the same configuration (their counts simply add up); the other fields come
    /// from `b`.
    pub fn merge(a: Option<&SimData>, b: Option<&SimData>) -> Option<SimData> {
        match (a, b) {
            (None, None) => None,
            (None, Some(b)) => Some(b.clone()),
            (Some(a), None) => Some(a.clone()),
            (Some(a), Some(b)) => {
                let mut m = b.clone();
                for i in 0..m.num_bins.min(a.num_bins) {
                    m.n[i] += a.n[i];
                    m.sa[i] += a.sa[i];
                    m.qa[i] += a.qa[i];
                    m.sb[i] += a.sb[i];
                    m.qb[i] += a.qb[i];
                    m.ab[i] += a.ab[i];
                }
                m.rounds += a.rounds;
                m.shoes += a.shoes;
                m.emergency += a.emergency;
                m.seconds += a.seconds;
                Some(m)
            }
        }
    }

    /// Adds a worker's tallies (call [`SimWorker::reset`] afterwards when the worker continues).
    pub fn add_from(&mut self, w: &SimWorker) {
        for i in 0..self.num_bins {
            self.n[i] += w.n[i];
            self.sa[i] += w.sa[i];
            self.qa[i] += w.qa[i];
            self.sb[i] += w.sb[i];
            self.qb[i] += w.qb[i];
            self.ab[i] += w.ab[i];
        }
        self.rounds += w.rounds;
        self.shoes += w.shoes;
        self.emergency += w.emergency;
    }
}

/// Count-bin lookup by (cards remaining, running count). Cards-remaining values that share a deck estimate share a
/// row, so for ¼/½/full-deck estimation or running-count play the table is only a few KB and stays in cache.
#[derive(Clone, Debug, PartialEq)]
pub struct BinLookup {
    pub rc_min: i32,
    pub rc_max: i32,
    pub width: i32,
    pub cr_row: Vec<i32>,
    pub rows: Vec<i16>,
}

/// Everything the simulation workers of one configuration share.
#[derive(Clone, Debug)]
pub struct SimPlan {
    pub rules: Rules,
    pub count: CountSystem,
    pub spots: i32,
    pub bins: BinLookup,
    /// The table's decisions as they can be played, and per cell the ones that don't depend on the count.
    pub flags: Vec<u8>,
    pub fixed: Vec<u8>,
    pub insure: Vec<bool>,
}

impl SimPlan {
    pub fn new(rules: &Rules, count: &CountSystem, table: &PlayTable, spots: i32) -> SimPlan {
        SimPlan::from_decisions(rules, count, &table.flags, &table.insure, spots)
    }

    /// The plan from the `flags` and `insure` of a [`PlayTable`], which are all a simulation needs of it.
    pub fn from_decisions(rules: &Rules, count: &CountSystem, flags: &[u8], insure: &[bool], spots: i32) -> SimPlan {
        let flags = playable(rules, flags);
        SimPlan {
            rules: rules.clone(),
            count: count.clone(),
            spots,
            bins: build_bins(rules, count),
            fixed: fixed_cells(&flags),
            flags,
            insure: insure.to_vec(),
        }
    }
}

/// Seed of simulation thread `idx` (0-based) in a run seeded with `seed`.
pub fn worker_seed(seed: u64, idx: i32) -> u64 {
    seed.wrapping_add((idx as u64).wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// Runs `rounds` rounds on `threads` threads like the C# Simulator: every thread deals its own shoe and takes
/// 250 000-round chunks until all are claimed. With one thread the result depends only on the seed.
#[cfg(not(target_arch = "wasm32"))]
pub fn simulate(plan: &SimPlan, rounds: i64, threads: i32, seed: u64) -> SimData {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    let start = std::time::Instant::now();
    let n = threads.max(1);
    let acc = Mutex::new(SimData::create(plan.spots));
    let claimed = AtomicI64::new(0);
    std::thread::scope(|scope| {
        for idx in 0..n {
            let (acc, claimed) = (&acc, &claimed);
            scope.spawn(move || {
                let mut w = SimWorker::new(plan, worker_seed(seed, idx));
                w.shuffle();
                loop {
                    let first = claimed.fetch_add(CHUNK, Ordering::Relaxed);
                    if first >= rounds {
                        break;
                    }
                    w.run(CHUNK.min(rounds - first));
                    acc.lock().expect("simulation results").add_from(&w);
                    w.reset();
                }
            });
        }
    });
    let mut d = acc.into_inner().expect("simulation results");
    d.threads = n;
    d.seed = seed;
    d.seconds = start.elapsed().as_secs_f64();
    d
}

pub fn estimate_decks(est: DeckEstimation, cards_remaining: i32) -> f64 {
    let cr = cards_remaining as f64;
    match est {
        DeckEstimation::QuarterDeck => dmax(1.0, (cr / 13.0).round()) / 4.0,
        DeckEstimation::HalfDeck => dmax(1.0, (cr / 26.0).round()) / 2.0,
        DeckEstimation::FullDeck => dmax(1.0, (cr / 52.0).round()),
        DeckEstimation::Exact => cards_remaining.max(6) as f64 / 52.0,
    }
}

/// Count value (TC or RC, in tag units) for a scaled running count and cards remaining.
pub fn metric_value(cs: &CountSystem, scale: i32, rc_scaled: i32, cards_remaining: i32) -> i32 {
    if cs.metric == CountMetric::RunningCount {
        return (rc_scaled as f64 / scale as f64 + 1e-9).floor() as i32;
    }
    let tc = rc_scaled as f64 / (scale as f64 * estimate_decks(cs.deck_est, cards_remaining));
    match cs.rounding {
        TcRounding::Truncate => (tc + if tc >= 0.0 { 1e-9 } else { -1e-9 }) as i32,
        // The same guard as the other two: an exact half (27 / (216 / 52) = 6.5) may come out a hair below it.
        TcRounding::Round => (tc + if tc >= 0.0 { 1e-9 } else { -1e-9 }).round() as i32,
        TcRounding::Floor => (tc + 1e-9).floor() as i32,
    }
}

pub fn build_bins(r: &Rules, cs: &CountSystem) -> BinLookup {
    let scale = cs.scale();
    let irc = round_even_i32(cs.irc(r.decks) * scale as f64);
    let (mut pos, mut neg) = (0i64, 0i64);
    for code in 0..20 {
        let rank = (code >> 1) + 1;
        let per_deck: i64 = if rank == 10 { 8 } else { 2 };
        let t = round_even_i32(cs.tag_of_code(code) * scale as f64) as i64;
        if t > 0 {
            pos += t * per_deck * r.decks as i64;
        } else {
            neg += t * per_deck * r.decks as i64;
        }
    }
    let rc_min = (irc as i64 + neg).max(-4000) as i32;
    let rc_max = (irc as i64 + pos).min(4000) as i32;
    let width = rc_max - rc_min + 1;
    let n_cards = r.total_cards();
    let mut cr_row = vec![0i32; n_cards as usize + 1];
    let mut rows: Vec<Vec<i16>> = Vec::new();
    for cr in 0..=n_cards {
        let row: Vec<i16> = (rc_min..=rc_max)
            .map(|rc| (metric_value(cs, scale, rc, cr).clamp(BIN_MIN, BIN_MAX) - BIN_MIN) as i16)
            .collect();
        if rows.last() != Some(&row) {
            rows.push(row);
        }
        cr_row[cr as usize] = (rows.len() as i32 - 1) * width;
    }
    BinLookup { rc_min, rc_max, width, cr_row, rows: rows.concat() }
}

/// Per cell: its flags when they are the same at every count (no index play), otherwise 0xFF.
pub fn fixed_cells(flags: &[u8]) -> Vec<u8> {
    (0..CELLS_PER_BIN)
        .map(|c| {
            let v = flags[c];
            let same = (1..NUM_BINS).all(|b| flags[b * CELLS_PER_BIN + c] == v);
            if same { v } else { 0xFF }
        })
        .collect()
}

/// The decisions as the simulator can play them: 21 and bust hands stand whatever the table says, and hands that may
/// not double under the rules don't.
fn playable(rules: &Rules, flags: &[u8]) -> Vec<u8> {
    let play = |(i, &f): (usize, &u8)| {
        let hand = i % CPB / 10;
        if hand == BUST || TABLES.total[hand] == 21 {
            flag::STAND
        } else if rules.can_double_total(hand as i32, hand > 21) {
            f
        } else {
            f & !flag::DOUBLE
        }
    };
    flags.iter().enumerate().map(play).collect()
}

const MAXH: usize = 8;
const MAX_SPOTS: usize = 7;
const CPB: usize = CELLS_PER_BIN;
/// Cards are stored packed: ((tag + TAG_BIAS) << 4) | rank, so one load gives both the rank and the count tag.
const TAG_BIAS: i32 = 512;
/// Columns of tables by rank: all that a card's four rank bits can say, so that looking one up needs no range check.
const RANKS: usize = 16;

/// While it is played, a hand is a single number: its row of ten strategy cells (hard totals, soft totals, pairs), 0
/// once it is bust. The next card and the next decision then take one table lookup each, where adding up totals and
/// aces takes branches that the processor often guesses wrong.
const HANDS: usize = CPB / 10;
const BUST: usize = 0;
const BLACKJACK: usize = soft_cell(21, 1) / 10;

struct HandTables {
    /// The hand after another card: `next[hand][rank]`.
    next: [[u8; RANKS]; HANDS],
    /// The hand of two cards (a pair counts as its total): `two[rank][rank]`.
    two: [[u8; RANKS]; RANKS],
    /// A hand's best total, 0 when it is bust.
    total: [i32; HANDS],
}

static TABLES: HandTables = hand_tables();

fn two_cards(a: usize, b: usize) -> usize {
    TABLES.two[a][b] as usize
}

fn with_card(hand: usize, card: usize) -> usize {
    TABLES.next[hand][card] as usize
}

const fn hand_tables() -> HandTables {
    /// The hand of cards adding up to `sum` with aces as 1.
    const fn hand(sum: usize, ace: bool) -> u8 {
        let row = if sum > 21 {
            BUST
        } else if ace && sum <= 11 {
            soft_cell(sum + 10, 1) / 10
        } else {
            hard_cell(sum, 1) / 10
        };
        row as u8
    }
    let mut t = HandTables { next: [[0; RANKS]; HANDS], two: [[0; RANKS]; RANKS], total: [0; HANDS] };
    // Every sum of two or more cards, without and with an ace.
    let mut i = 2 * 2;
    while i < 2 * 22 {
        let (sum, ace) = (i / 2, i % 2 == 1);
        let h = hand(sum, ace) as usize;
        t.total[h] = (if ace && sum <= 11 { sum + 10 } else { sum }) as i32;
        let mut c = 1;
        while c <= 10 {
            t.next[h][c] = hand(sum + c, ace || c == 1);
            c += 1;
        }
        i += 1;
    }
    let mut a = 1;
    while a <= 10 {
        let mut b = 1;
        while b <= 10 {
            t.two[a][b] = hand(a + b, a == 1 || b == 1);
            b += 1;
        }
        a += 1;
    }
    t
}

fn split_mix(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One simulation thread: its own shoe, random generator and tallies.
pub struct SimWorker {
    n_cards: i32,
    cut: i32,
    spots: usize,
    max_hands: usize,
    rc_min: i32,
    rc_max: i32,
    irc: i32,
    bj20: i32,
    spot_a: usize,
    spot_b: Option<usize>,
    das: bool,
    rsa: bool,
    hsa: bool,
    peek: bool,
    takes_all: bool,
    burn: bool,
    es_peek: bool,
    surr_at_turn: bool,
    ins_on: bool,
    late_surr: bool,
    /// Hands the dealer takes another card to.
    dealer_draws: [bool; HANDS],
    insure: Vec<bool>,
    count: CountSystem,
    scale: i32,
    shoe: Vec<i32>,
    base_shoe: Vec<i32>,
    pos: i32,
    rc: i32,
    round_start: i32,
    hole_v: i32,
    hole_hidden: bool,
    must_shuffle: bool,
    fresh_shoe: bool,
    rng: [u64; 4],
    rbuf: u64,
    rhave: bool,
    bin_rows: Vec<i16>,
    cr_row: Vec<i32>,
    /// Decision flags by hand and upcard, 0xFF where they depend on the count: then `flags` has them.
    fixed: [[u8; RANKS]; HANDS],
    flags: Vec<u8>,
    p1: [usize; MAX_SPOTS],
    p2: [usize; MAX_SPOTS],
    status: [i32; MAX_SPOTS],
    insured: [bool; MAX_SPOTS],
    result: [i32; MAX_SPOTS],
    n_hands: [usize; MAX_SPOTS],
    h_total: [[i32; MAXH]; MAX_SPOTS],
    h_bet: [[i32; MAXH]; MAX_SPOTS],
    pub n: Vec<i64>,
    pub sa: Vec<i64>,
    pub qa: Vec<i64>,
    pub sb: Vec<i64>,
    pub qb: Vec<i64>,
    pub ab: Vec<i64>,
    pub rounds: i64,
    pub shoes: i64,
    pub emergency: i64,
}

impl SimWorker {
    pub fn new(plan: &SimPlan, seed: u64) -> SimWorker {
        let r = &plan.rules;
        let cs = &plan.count;
        let n_cards = r.total_cards();
        let spots = plan.spots.clamp(1, MAX_SPOTS as i32);
        let peek = r.hole_card == HoleCardRule::UsPeek;
        let es_peek = peek && r.surrender == SurrenderRule::Early;
        let scale = cs.scale();
        let packed: [i32; 20] = std::array::from_fn(|code| {
            ((round_even_i32(cs.tag_of_code(code) * scale as f64) + TAG_BIAS) << 4) | ((code as i32 >> 1) + 1)
        });
        let mut base_shoe = Vec::with_capacity(n_cards as usize);
        for _ in 0..r.decks {
            for rk in 1..=10usize {
                let per = if rk == 10 { 8 } else { 2 };
                for _ in 0..per {
                    base_shoe.push(packed[(rk - 1) * 2]);
                    base_shoe.push(packed[(rk - 1) * 2 + 1]);
                }
            }
        }
        let mut x = seed;
        let rng = [split_mix(&mut x), split_mix(&mut x), split_mix(&mut x), split_mix(&mut x)];
        let spots = spots as usize;
        let mut fixed = [[flag::STAND; RANKS]; HANDS];
        for (cell, &f) in plan.fixed.iter().enumerate() {
            fixed[cell / 10][cell % 10 + 1] = f;
        }
        SimWorker {
            n_cards,
            cut: r.cut_card(spots as i32),
            spots,
            max_hands: r.max_split_hands.clamp(1, crate::types::MAX_SPLIT_LIMIT) as usize,
            rc_min: plan.bins.rc_min,
            rc_max: plan.bins.rc_max,
            irc: round_even_i32(cs.irc(r.decks) * scale as f64),
            bj20: round_even_i32(r.blackjack_pays * 20.0),
            spot_a: spots - 1,
            spot_b: if spots >= 2 { Some(spots - 2) } else { None },
            das: r.das,
            rsa: r.resplit_aces,
            hsa: r.hit_split_aces,
            peek,
            takes_all: r.hole_card == HoleCardRule::Enhc,
            burn: r.burn_card,
            es_peek,
            surr_at_turn: r.surrender != SurrenderRule::None && !es_peek,
            ins_on: r.insurance,
            late_surr: r.surrender == SurrenderRule::Late,
            dealer_draws: std::array::from_fn(|h| match TABLES.total[h] {
                0 => false,
                17 => r.h17 && h == soft_cell(17, 1) / 10,
                t => t < 17,
            }),
            insure: plan.insure.clone(),
            count: cs.clone(),
            scale,
            shoe: base_shoe.clone(),
            base_shoe,
            pos: 0,
            rc: 0,
            round_start: 0,
            hole_v: -1,
            hole_hidden: false,
            must_shuffle: false,
            fresh_shoe: false,
            rng,
            rbuf: 0,
            rhave: false,
            bin_rows: plan.bins.rows.clone(),
            cr_row: plan.bins.cr_row.clone(),
            fixed,
            flags: plan.flags.clone(),
            p1: [0; MAX_SPOTS],
            p2: [0; MAX_SPOTS],
            status: [0; MAX_SPOTS],
            insured: [false; MAX_SPOTS],
            result: [0; MAX_SPOTS],
            n_hands: [0; MAX_SPOTS],
            h_total: [[0; MAXH]; MAX_SPOTS],
            h_bet: [[0; MAXH]; MAX_SPOTS],
            n: vec![0; NUM_BINS],
            sa: vec![0; NUM_BINS],
            qa: vec![0; NUM_BINS],
            sb: vec![0; NUM_BINS],
            qb: vec![0; NUM_BINS],
            ab: vec![0; NUM_BINS],
            rounds: 0,
            shoes: 0,
            emergency: 0,
        }
    }

    /// xoshiro256**.
    #[inline]
    fn next(&mut self) -> u64 {
        let s = &mut self.rng;
        let r = s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(45);
        r
    }

    /// Uniform integer in [0, n), using each 64-bit generator output as two 32-bit draws.
    #[inline]
    fn next_int(&mut self, n: i32) -> i32 {
        let x = if self.rhave {
            self.rhave = false;
            self.rbuf as u32
        } else {
            self.rbuf = self.next();
            self.rhave = true;
            (self.rbuf >> 32) as u32
        };
        ((x as u64 * n as u64) >> 32) as i32
    }

    /// Clears the tallies (the shoe and the generator carry on).
    pub fn reset(&mut self) {
        for v in [&mut self.n, &mut self.sa, &mut self.qa, &mut self.sb, &mut self.qb, &mut self.ab] {
            v.fill(0);
        }
        self.rounds = 0;
        self.shoes = 0;
        self.emergency = 0;
    }

    /// New shoe. Cards are shuffled lazily: each draw takes a uniformly random card from the undealt part of the
    /// array (one Fisher–Yates step), which is equivalent to a full shuffle but only pays for cards actually dealt.
    pub fn shuffle(&mut self) {
        self.pos = 0;
        self.rc = self.irc;
        self.must_shuffle = false;
        self.fresh_shoe = true;
        if self.burn {
            self.draw_hidden();
        }
    }

    /// The shoe ran out mid-round: like a dealer, shuffle the discards (not the cards on the table) and continue.
    /// The count restarts from the cards still in view; the whole shoe is reshuffled after this round.
    fn mid_round_reshuffle(&mut self) {
        if self.round_start <= 0 {
            return;
        }
        self.shoe.rotate_left(self.round_start as usize);
        let in_play = self.n_cards - self.round_start;
        let mut rc = self.irc;
        for &v in &self.shoe[..in_play as usize] {
            rc += (v >> 4) - TAG_BIAS;
        }
        if self.hole_hidden && self.hole_v >= 0 {
            rc -= (self.hole_v >> 4) - TAG_BIAS;
        }
        self.rc = rc;
        self.pos = in_play;
        self.round_start = 0;
        self.must_shuffle = true;
        self.emergency += 1;
    }

    /// Deals and plays `rounds` rounds, in blocks: browsers start WebAssembly code in a quickly compiled, slow version
    /// and change to the fast one only where a function is called, so one long loop would stay slow until its end.
    pub fn run(&mut self, rounds: i64) {
        let mut left = rounds;
        while left > 0 {
            let block = left.min(BLOCK);
            self.play_block(block);
            left -= block;
        }
        self.rounds += rounds;
    }

    /// What a usual round needs is compiled into this one loop, hence `inline(always)` below: left to itself, the
    /// compiler keeps some parts separate and the simulation takes a tenth longer.
    #[inline(never)]
    fn play_block(&mut self, rounds: i64) {
        for _ in 0..rounds {
            self.play_round();
        }
    }

    #[inline(always)]
    fn bin(&self) -> usize {
        let cr = (self.n_cards - self.pos).max(0);
        if self.rc < self.rc_min || self.rc > self.rc_max {
            return self.outside_bin(self.rc, cr);
        }
        self.bin_rows[(self.cr_row[cr as usize] + (self.rc - self.rc_min)) as usize] as usize
    }

    /// The bin of a running count the table doesn't hold. The table stops at 4000 scaled units either side; only
    /// custom counts with very fine tags (thirds and twentieths mixed) and many decks get beyond it.
    #[cold]
    fn outside_bin(&self, r: i32, cr: i32) -> usize {
        (metric_value(&self.count, self.scale, r, cr).clamp(BIN_MIN, BIN_MAX) - BIN_MIN) as usize
    }

    /// Decision flags at the current count; hands without index plays skip the count lookup.
    #[inline(always)]
    fn decide(&self, hand: usize, up: usize) -> u8 {
        let f = self.fixed[hand][up];
        if f != 0xFF { f } else { self.flags[self.bin() * CPB + hand * 10 + up - 1] }
    }

    /// Deals a card face up: returns its rank and adds its tag to the running count.
    #[inline(always)]
    fn draw(&mut self) -> usize {
        let v = self.draw_hidden();
        self.rc += (v >> 4) - TAG_BIAS;
        (v & 15) as usize
    }

    /// Deals a card face down (packed value, not counted).
    #[inline(always)]
    fn draw_hidden(&mut self) -> i32 {
        if self.pos >= self.n_cards {
            self.mid_round_reshuffle();
            if self.pos >= self.n_cards {
                self.emergency += 1;
                let i = self.next_int(self.n_cards) as usize;
                return self.base_shoe[i];
            }
        }
        let p = self.pos;
        let j = (p + self.next_int(self.n_cards - p)) as usize;
        let v = self.shoe[j];
        self.shoe.swap(j, p as usize);
        self.pos = p + 1;
        v
    }

    fn wants_surrender(&self, c1: usize, c2: usize, up: usize) -> bool {
        if c1 == c2 {
            let pf = self.decide(pair_cell(c1, 1) / 10, up);
            if (pf & flag::SURRENDER) != 0 {
                return true;
            }
            if (pf & flag::SPLIT) != 0 && self.max_hands >= 2 {
                return false;
            }
        }
        (self.decide(two_cards(c1, c2), up) & flag::SURRENDER) != 0
    }

    /// Plays a hand whose first decision is `f`. Returns the hand it becomes and its bet.
    #[inline(always)]
    fn play_hand(&mut self, mut hand: usize, mut f: u8, up: usize, may_double: bool) -> (usize, i32) {
        if (f & flag::DOUBLE) != 0 && may_double {
            let c = self.draw();
            return (with_card(hand, c), 2);
        }
        while (f & flag::STAND) == 0 {
            let c = self.draw();
            hand = with_card(hand, c);
            f = self.decide(hand, up);
        }
        (hand, 1)
    }

    /// Plays a spot of two different cards, which stays one hand. Returns its total, 0 when it is out of the round.
    #[inline(always)]
    fn play_spot(&mut self, s: usize, up: usize) -> i32 {
        let hand = two_cards(self.p1[s], self.p2[s]);
        let f = self.decide(hand, up);
        if self.surr_at_turn && (f & flag::SURRENDER) != 0 {
            self.status[s] = 1;
            return 0;
        }
        let (hand, bet) = self.play_hand(hand, f, up, true);
        let total = TABLES.total[hand];
        self.n_hands[s] = 1;
        self.h_total[s][0] = total;
        self.h_bet[s][0] = bet;
        total
    }

    /// Plays a spot of two equal cards, split as often as the strategy and the rules have it. Returns its best total,
    /// 0 when all its hands are out of the round.
    #[inline(never)]
    fn play_pair(&mut self, s: usize, up: usize) -> i32 {
        let a = self.p1[s];
        if self.surr_at_turn && self.wants_surrender(a, a, up) {
            self.status[s] = 1;
            return 0;
        }
        let mut nh = 1;
        let mut split = false;
        let mut best = 0;
        let mut h = 0;
        while h < nh {
            // The first hand has its second card already; hands split off get theirs when their turn comes.
            let mut b = if h == 0 { a } else { self.draw() };
            while a == b && nh < self.max_hands && (a != 1 || !split || self.rsa) {
                if (self.decide(pair_cell(a, 1) / 10, up) & flag::SPLIT) == 0 {
                    break;
                }
                nh += 1;
                split = true;
                b = self.draw();
            }
            let mut hand = two_cards(a, b);
            let mut bet = 1;
            if !split || a != 1 || self.hsa {
                // Split aces may be hit (HSA) but not doubled, as in the combinatorial analysis.
                let f = self.decide(hand, up);
                (hand, bet) = self.play_hand(hand, f, up, !split || (self.das && a != 1));
            }
            let total = TABLES.total[hand];
            self.h_total[s][h] = total;
            self.h_bet[s][h] = bet;
            best = best.max(total);
            h += 1;
        }
        self.n_hands[s] = nh;
        best
    }

    #[inline(always)]
    fn record(&mut self, bin: usize) {
        let a = self.result[self.spot_a] as i64;
        self.n[bin] += 1;
        self.sa[bin] += a;
        self.qa[bin] += a * a;
        if let Some(spot_b) = self.spot_b {
            let b = self.result[spot_b] as i64;
            self.sb[bin] += b;
            self.qb[bin] += b * b;
            self.ab[bin] += a * b;
        }
    }

    #[inline(always)]
    fn play_round(&mut self) {
        if self.pos >= self.cut || self.must_shuffle {
            self.shuffle();
        }
        // A shoe counts once a round is dealt from it (not the shuffle that starts each worker).
        if self.fresh_shoe {
            self.shoes += 1;
            self.fresh_shoe = false;
        }
        self.round_start = self.pos;
        self.hole_hidden = false;
        self.hole_v = -1;
        let bet_bin = self.bin();
        let spots = self.spots;
        for s in 0..spots {
            self.p1[s] = self.draw();
        }
        let up = self.draw();
        for s in 0..spots {
            self.p2[s] = self.draw();
        }
        let mut hole = 0;
        if self.peek {
            self.hole_v = self.draw_hidden();
            hole = (self.hole_v & 15) as usize;
            self.hole_hidden = true;
        }

        for s in 0..spots {
            self.insured[s] = false;
            self.status[s] = if two_cards(self.p1[s], self.p2[s]) == BLACKJACK { 2 } else { 0 };
        }
        if self.es_peek {
            for s in 0..spots {
                if self.status[s] == 0 && self.wants_surrender(self.p1[s], self.p2[s], up) {
                    self.status[s] = 1;
                }
            }
        }
        if up == 1 && self.ins_on && self.insure[self.bin()] {
            for s in 0..spots {
                if self.status[s] != 1 {
                    self.insured[s] = true;
                }
            }
        }

        let mut dealer_bj = false;
        if self.peek {
            dealer_bj = two_cards(up, hole) == BLACKJACK;
            if dealer_bj {
                self.rc += (self.hole_v >> 4) - TAG_BIAS;
                self.hole_hidden = false;
                for s in 0..spots {
                    let mut res = match self.status[s] {
                        1 => -10,
                        2 => 0,
                        _ => -20,
                    };
                    if self.insured[s] {
                        res += 20;
                    }
                    self.result[s] = res;
                }
                self.record(bet_bin);
                return;
            }
        }

        // Not 0 when a hand is left that the dealer has to play against.
        let mut live = 0;
        for s in 0..spots {
            if self.status[s] != 0 {
                continue;
            }
            live |= if self.p1[s] == self.p2[s] { self.play_pair(s, up) } else { self.play_spot(s, up) };
        }

        if self.peek {
            self.rc += (self.hole_v >> 4) - TAG_BIAS;
            self.hole_hidden = false;
        } else {
            hole = self.draw();
            dealer_bj = two_cards(up, hole) == BLACKJACK;
        }
        let mut dealer = two_cards(up, hole);
        if live != 0 && !dealer_bj {
            while self.dealer_draws[dealer] {
                let c = self.draw();
                dealer = with_card(dealer, c);
            }
        }
        // A bust dealer counts as 1: below every hand still in the round, above the 0 of a bust one, which loses anyway.
        let d_final = TABLES.total[dealer].max(1);

        for s in 0..spots {
            let hands = 0..self.n_hands[s];
            let mut res = match self.status[s] {
                1 => {
                    if dealer_bj && self.late_surr {
                        -20
                    } else {
                        -10
                    }
                }
                2 => {
                    if dealer_bj {
                        0
                    } else {
                        self.bj20
                    }
                }
                _ if dealer_bj => {
                    if self.takes_all {
                        -20 * self.h_bet[s][hands].iter().sum::<i32>()
                    } else {
                        -20
                    }
                }
                _ => {
                    let mut res = 0;
                    for h in hands {
                        let t = self.h_total[s][h];
                        res += self.h_bet[s][h] * 20 * ((t > d_final) as i32 - (t < d_final) as i32);
                    }
                    res
                }
            };
            if self.insured[s] {
                res += if dealer_bj { 20 } else { -10 };
            }
            self.result[s] = res;
        }
        self.record(bet_bin);
    }
}
