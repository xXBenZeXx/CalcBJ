//! Basic strategy with exact card removal (`CaEngine::basic_strategy`): plays that the analysis's fixed draw odds got
//! wrong in one- and two-deck games, checked against an independent exact calculation and the published charts;
//! 16 v T with surrender, whose fallback for hands of three or more cards is stand; the chart's hit and split values
//! against a calculation card by card; and that no single change of any decision does better.

use calcbj_engine::strategy::{self, CELLS_PER_BIN, action_code, hard_cell, pair_cell, soft_cell};
use calcbj_engine::{
    CaEngine, CountSystem, DoubleRule, HoleCardRule, IndexMode, Rules, StrategyConfig, SurrenderRule, basic_for,
    dealer_outcomes, flag, full_shoe, house_edge_off_top,
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn rules(decks: i32, h17: bool, das: bool, surrender: SurrenderRule, max_split_hands: i32) -> Rules {
    Rules { decks, h17, das, surrender, max_split_hands, ..Rules::default() }
}

fn code(r: &Rules, kind: char, total: usize, up: usize) -> &'static str {
    let sc = StrategyConfig { mode: IndexMode::BasicOnly, ..StrategyConfig::default() };
    let pt = strategy::build(r, &CountSystem::default(), &sc);
    let cell = match kind {
        'P' => pair_cell(total, up),
        'S' => soft_cell(total, up),
        _ => hard_cell(total, up),
    };
    action_code(pt.basic()[cell], kind == 'P')
}

#[test]
fn exact_plays_in_one_and_two_decks() {
    use SurrenderRule::{Late, None};
    let cases = [
        (rules(2, false, true, None, 4), 'H', 11, 1, "D"),
        (rules(1, false, true, None, 4), 'S', 13, 4, "D"),
        (rules(1, false, true, None, 4), 'S', 19, 6, "Ds"),
        (rules(1, false, true, Late, 4), 'H', 16, 1, "R"),
        (rules(2, true, true, None, 4), 'S', 18, 2, "Ds"),
        (rules(2, false, true, None, 4), 'P', 6, 7, "P"),
        (rules(2, false, true, None, 4), 'P', 7, 8, "P"),
        (rules(2, true, true, None, 4), 'P', 6, 7, "P"),
        (rules(2, true, true, None, 4), 'P', 7, 8, "P"),
        (rules(1, true, true, None, 4), 'P', 9, 1, "P"),
        (rules(1, true, false, None, 2), 'P', 2, 3, "P"),
        (rules(1, false, false, None, 2), 'P', 2, 3, "P"),
    ];
    for (r, kind, total, up, want) in cases {
        assert_eq!(code(&r, kind, total, up), want, "{} {kind}{total} v {up}", r.describe());
    }
}

#[test]
fn sixteen_v_ten_with_surrender_stands_on_three_cards() {
    for (r, want) in [
        (rules(1, true, true, SurrenderRule::Late, 4), "Rs"),
        (rules(6, true, true, SurrenderRule::Late, 4), "Rs"),
        (rules(6, false, true, SurrenderRule::Early, 4), "Rs"),
        (rules(6, true, true, SurrenderRule::None, 4), "H"),
        (rules(1, true, true, SurrenderRule::None, 4), "H"),
    ] {
        assert_eq!(code(&r, 'H', 16, 10), want, "{}", r.describe());
    }
    // The better fallback turns this one-deck game into a (small) player edge.
    assert!(house_edge_off_top(&rules(1, true, true, SurrenderRule::Late, 4)) > 0.0);
}

/// Plays hands against one upcard by a strategy's flags, card by card and every card out of the shoe: an independent
/// calculation of what a hit or a split is worth from the deal, where a dealer blackjack loses the bet.
struct ByHand<'a> {
    r: &'a Rules,
    flags: &'a [u8],
    up: usize,
    /// Worth of the hands of three or more cards, by the player's cards, their hard total and whether they hold an ace.
    memo: HashMap<([u8; 11], usize, bool), f64>,
}

impl ByHand<'_> {
    fn left(&self, held: &[u8; 11]) -> [f64; 11] {
        let shoe = full_shoe(self.r.decks as f64);
        std::array::from_fn(|r| shoe[r] - f64::from(held[r]) - if r == self.up { 1.0 } else { 0.0 })
    }

    fn best(h: usize, ace: bool) -> usize {
        if ace && h <= 11 { h + 10 } else { h }
    }

    fn flag(&self, h: usize, ace: bool) -> u8 {
        self.flags[if ace && h <= 11 { soft_cell(h + 10, self.up) } else { hard_cell(h, self.up) }]
    }

    fn stand(&self, held: &[u8; 11], total: usize) -> f64 {
        let d = dealer_outcomes(self.up, self.r.h17, &self.left(held));
        let made: f64 = (17..=21)
            .zip(&d)
            .map(|(t, p)| {
                if total > t {
                    *p
                } else if total < t {
                    -p
                } else {
                    0.0
                }
            })
            .sum();
        made + d[5] - d[6]
    }

    /// One more card, and then the strategy's play or, for a double, none.
    fn draw(&mut self, held: &[u8; 11], h: usize, ace: bool, double: bool) -> f64 {
        let left = self.left(held);
        let n: f64 = left.iter().sum();
        let mut ev = 0.0;
        for x in 1..=10 {
            if left[x] <= 0.0 {
                continue;
            }
            let (mut held, h, ace) = (*held, h + x, ace || x == 1);
            held[x] += 1;
            let v = if h > 21 {
                -1.0
            } else if double {
                self.stand(&held, Self::best(h, ace))
            } else {
                self.play(&held, h, ace)
            };
            ev += left[x] / n * v;
        }
        ev
    }

    fn play(&mut self, held: &[u8; 11], h: usize, ace: bool) -> f64 {
        let key = (*held, h, ace);
        if let Some(&v) = self.memo.get(&key) {
            return v;
        }
        let best = Self::best(h, ace);
        let v = if best == 21 || self.flag(h, ace) & flag::STAND != 0 {
            self.stand(held, best)
        } else {
            self.draw(held, h, ace, false)
        };
        self.memo.insert(key, v);
        v
    }

    /// A pair of `a` split once (`max_split_hands` 2) where a dealer blackjack takes every bet: twice one of its hands.
    fn split(&mut self, a: usize) -> f64 {
        let mut pair = [0; 11];
        pair[a] = 2;
        let left = self.left(&pair);
        let n: f64 = left.iter().sum();
        let mut ev = 0.0;
        for x in 1..=10 {
            let (mut held, h, ace) = (pair, a + x, a == 1 || x == 1);
            held[x] += 1;
            let best = Self::best(h, ace);
            let f = self.flag(h, ace);
            let v = if a == 1 || best == 21 {
                self.stand(&held, best)
            } else if f & flag::DOUBLE != 0 && self.r.das && self.r.can_double_total(h as i32, best != h) {
                2.0 * self.draw(&held, h, ace, true)
            } else if f & flag::STAND != 0 {
                self.stand(&held, best)
            } else {
                self.draw(&held, h, ace, false)
            };
            ev += left[x] / n * v;
        }
        2.0 * ev
    }
}

/// The chart's hit and split values are what these plays are worth when the finished strategy plays on. The last step of
/// the calculation can still turn a decision: 16 v T stands with surrender, soft 18 v A stands with 2 decks S17. Hands
/// that draw to such a total are then worth something else, which CalcBJ up to 0.1.7 left out (with 1 deck and late
/// surrender it showed the hit of A,5 v T 0.0055 too low).
#[test]
fn hit_and_split_values_follow_the_finished_strategy() {
    use SurrenderRule::{Early, Late, None};
    let games = [
        rules(1, true, true, Late, 4),
        rules(6, true, true, Late, 4),
        rules(2, false, true, Early, 4),
        rules(2, false, true, None, 4),
        Rules { hole_card: HoleCardRule::Enhc, ..rules(1, true, true, Late, 2) },
    ];
    for r in &games {
        let basic = basic_for(r).0;
        let stands = basic.flags[hard_cell(16, 10)] & flag::STAND != 0;
        assert_eq!(stands, r.surrender != None, "{}: 16 v T", r.describe());
        for up in 1..=10 {
            let mut by_hand = ByHand { r, flags: &basic.flags, up, memo: HashMap::new() };
            // Per hard or soft cell: the chance of its two-card hands, and their hit values weighted with it.
            let mut cells = vec![(0.0, 0.0); pair_cell(1, 1)];
            for a in 1..=10 {
                for b in a..=10 {
                    if (a, b) == (1, 10) {
                        continue;
                    }
                    let mut held = [0; 11];
                    let mut left = by_hand.left(&held);
                    let mut chance = if a == b { 1.0 } else { 2.0 };
                    for x in [a, b] {
                        chance *= left[x];
                        left[x] -= 1.0;
                        held[x] += 1;
                    }
                    let hit = by_hand.draw(&held, a + b, a == 1, false);
                    let cell = if a == 1 { soft_cell(a + b + 10, up) } else { hard_cell(a + b, up) };
                    cells[cell].0 += chance;
                    cells[cell].1 += chance * hit;
                    if a == b && r.max_split_hands == 2 && r.dealer_bj_takes_all() {
                        let (own, chart) = (by_hand.split(a), basic.cell_ev[pair_cell(a, up) * 5 + 4]);
                        assert!(
                            (own - chart).abs() < 1e-12,
                            "{}: split {a},{a} v {up} {chart}, not {own}",
                            r.describe()
                        );
                    }
                }
            }
            for (cell, (chance, sum)) in cells.into_iter().enumerate().filter(|c| c.1.0 > 0.0) {
                let (own, chart) = (sum / chance, basic.cell_ev[cell * 5 + 1]);
                let hand =
                    if cell >= 220 { format!("soft {}", (cell - 220) / 10) } else { format!("hard {}", cell / 10) };
                assert!((own - chart).abs() < 1e-12, "{}: hit {hand} v {up} {chart}, not {own}", r.describe());
            }
        }
    }
}

/// Basic strategy must be the best there is. Every decision of every chart cell (stand or hit, double, surrender,
/// split) is changed in turn and the changed strategy's exact off-the-top expectation worked out: none may gain more
/// than 0.0001%. A wrong cell fails this even when it costs 0.001%, which the published house edges and the
/// simulations can't see. Two known leftovers stay below the limit (found in 77 of 600 rule sets, nothing else in any
/// of them): with two decks and DAS, doubling soft 17 v 2 gains up to 0.00006%, because the hands made by splitting
/// sixes use that cell too; with three decks and surrender, hitting 16 v 9 gains 0.00007%, because the cell's average
/// still counts the pair of eights, which is split.
#[test]
fn no_single_change_improves_basic_strategy() {
    use SurrenderRule::{Early, Late, None};
    let games = [
        ("6D H17 DAS LS", rules(6, true, true, Late, 4)),
        ("6D S17 DAS noSurr", rules(6, false, true, None, 4)),
        ("2D H17 DAS noSurr", rules(2, true, true, None, 4)),
        ("2D S17 DAS noSurr", rules(2, false, true, None, 4)),
        ("1D S17 noDAS SP2", rules(1, false, false, None, 2)),
        ("1D H17 DAS LS", rules(1, true, true, Late, 4)),
        ("1D S17 DAS LS", rules(1, false, true, Late, 4)),
        ("8D S17 DAS ENHC", Rules { hole_card: HoleCardRule::Enhc, ..rules(8, false, true, None, 4) }),
        (
            "6D S17 DAS ES RSA HSA SP3",
            Rules { resplit_aces: true, hit_split_aces: true, ..rules(6, false, true, Early, 3) },
        ),
        (
            "2D S17 noDAS D10 6:5",
            Rules { double_on: DoubleRule::TenToEleven, blackjack_pays: 1.2, ..rules(2, false, false, None, 4) },
        ),
        ("4D H17 DAS LS OBO", Rules { hole_card: HoleCardRule::EnhcObo, ..rules(4, true, true, Late, 4) }),
        ("3D S17 DAS no splitting", rules(3, false, true, None, 1)),
    ];
    let failures: Vec<String> = games.iter().filter_map(|(label, r)| best_play(label, r).err()).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Changes each decision of basic strategy in turn (on all CPU threads) and checks that none gains.
fn best_play(label: &str, r: &Rules) -> Result<(), String> {
    const BITS: [u8; 4] = [flag::STAND, flag::DOUBLE, flag::SURRENDER, flag::SPLIT];
    const NAMES: [&str; 4] = ["stand/hit", "double", "surrender", "split"];
    let start = std::time::Instant::now();
    let (basic, _, off_top) = basic_for(r);
    let jobs = CELLS_PER_BIN * 4;
    let gains = Mutex::new(vec![0.0; jobs]);
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut eng = CaEngine::new(r);
                let mut alt = basic.clone();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= jobs {
                        break;
                    }
                    let (cell, bit) = (i / 4, BITS[i % 4]);
                    // The split bit belongs to the pair cells, and only where the rules let the player split.
                    if bit == flag::SPLIT && (cell < pair_cell(1, 1) || r.max_split_hands < 2) {
                        continue;
                    }
                    alt.flags[cell] ^= bit;
                    let gain = eng.exact_off_top(&alt) - off_top;
                    alt.flags[cell] ^= bit;
                    gains.lock().expect("gains")[i] = gain;
                }
            });
        }
    });
    let gains = gains.into_inner().expect("gains");
    let changed = gains.iter().filter(|&&g| g != 0.0).count();
    let mut at = 0;
    for (i, &g) in gains.iter().enumerate() {
        if g > gains[at] {
            at = i;
        }
    }
    let (c, up) = (at / 4, at / 4 % 10 + 1);
    let hand = if c >= 440 {
        format!("pair of {}", (c - 440) / 10 + 1)
    } else if c >= 220 {
        format!("soft {}", (c - 220) / 10)
    } else {
        format!("hard {}", c / 10)
    };
    let place = format!("{hand} v {up}, {}", NAMES[at % 4]);
    println!(
        "{label:<28} player EV {:8.4}%   {changed} changed decisions tried, best gain {:.7}%{}   ({} ms)",
        off_top * 100.0,
        gains[at].max(0.0) * 100.0,
        if gains[at] > 0.0 { format!(" ({place})") } else { String::new() },
        start.elapsed().as_millis()
    );
    if changed <= 300 {
        return Err(format!("{label}: only {changed} changed decisions had an effect"));
    }
    if gains[at] > 1e-6 {
        return Err(format!("{label}: {place} gains {:.6}%", gains[at] * 100.0));
    }
    Ok(())
}
