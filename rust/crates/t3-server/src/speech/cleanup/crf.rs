//! Linear-chain CRFs over the tagger's scores. `libm` is the same exponential and logarithm V8
//! uses, so posteriors at a threshold fall on the same side.

#[derive(Debug)]
pub(crate) struct Crf {
    pub start: Vec<f64>,
    pub end: Vec<f64>,
    /// Indexed `[from][to]`.
    pub trans: Vec<Vec<f64>>,
}

const NEG: f64 = f64::NEG_INFINITY;

fn argmax(values: impl Iterator<Item = f64>) -> (usize, f64) {
    values.enumerate().fold(
        (0, NEG),
        |best, (at, value)| {
            if value > best.1 { (at, value) } else { best }
        },
    )
}

fn lse(values: impl Iterator<Item = f64>) -> f64 {
    values.fold(NEG, |sum, value| {
        if sum == NEG {
            value
        } else if value == NEG {
            sum
        } else {
            sum.max(value) + libm::log1p(libm::exp(-(sum - value).abs()))
        }
    })
}

struct Posteriors {
    alpha: Vec<Vec<f64>>,
    beta: Vec<Vec<f64>>,
    z: f64,
}

impl Crf {
    fn states(&self) -> std::ops::Range<usize> {
        0..self.start.len()
    }

    fn first(&self, row: &[f64]) -> Vec<f64> {
        self.states().map(|j| self.start[j] + row[j]).collect()
    }

    fn viterbi(&self, emissions: &[Vec<f64>]) -> Vec<usize> {
        let Some(first) = emissions.first() else {
            return Vec::new();
        };
        let mut previous = self.first(first);
        let mut back = Vec::with_capacity(emissions.len());
        for row in &emissions[1..] {
            let mut pointers = Vec::with_capacity(previous.len());
            previous = self
                .states()
                .map(|j| {
                    let (from, _) = argmax(self.states().map(|i| previous[i] + self.trans[i][j]));
                    pointers.push(from);
                    previous[from] + self.trans[from][j] + row[j]
                })
                .collect();
            back.push(pointers);
        }
        let mut path = vec![0; emissions.len()];
        let last = path.len() - 1;
        path[last] = argmax(self.states().map(|i| previous[i] + self.end[i])).0;
        for t in (1..=last).rev() {
            path[t - 1] = back[t - 1][path[t]];
        }
        path
    }

    fn forward(&self, row: &[f64], previous: &[f64], deleted: bool) -> Vec<f64> {
        self.states()
            .map(|j| {
                if deleted && j == 0 {
                    return NEG;
                }
                row[j] + lse(self.states().map(|i| previous[i] + self.trans[i][j]))
            })
            .collect()
    }

    fn posteriors(&self, emissions: &[Vec<f64>]) -> Option<Posteriors> {
        let n = emissions.len();
        let mut alpha = vec![self.first(&emissions[0])];
        for t in 1..n {
            alpha.push(self.forward(&emissions[t], &alpha[t - 1], false));
        }
        let mut beta = vec![Vec::new(); n];
        beta[n - 1].clone_from(&self.end);
        for t in (0..n - 1).rev() {
            beta[t] = self
                .states()
                .map(|i| {
                    lse(self
                        .states()
                        .map(|j| self.trans[i][j] + emissions[t + 1][j] + beta[t + 1][j]))
                })
                .collect();
        }
        let z = lse(self.states().map(|i| alpha[n - 1][i] + self.end[i]));
        z.is_finite().then_some(Posteriors { alpha, beta, z })
    }

    /// Viterbi; then a run of states other than KEEP stays only when the joint posterior that
    /// every position in it is not KEEP reaches `floor`.
    pub fn gated(&self, emissions: &[Vec<f64>], floor: f64) -> Vec<usize> {
        let mut path = self.viterbi(emissions);
        if path.is_empty() {
            return path;
        }
        let Some(post) = self.posteriors(emissions) else {
            return vec![0; path.len()];
        };
        let mut a = 0;
        while a < path.len() {
            if path[a] == 0 {
                a += 1;
                continue;
            }
            let b = (a..path.len())
                .find(|&t| path[t] == 0)
                .unwrap_or(path.len());
            let mut restricted = post.alpha[a].clone();
            restricted[0] = NEG;
            for row in &emissions[a + 1..b] {
                restricted = self.forward(row, &restricted, true);
            }
            let mass = lse(self
                .states()
                .skip(1)
                .map(|j| restricted[j] + post.beta[b - 1][j]));
            if libm::exp(mass - post.z) < floor {
                path[a..b].fill(0);
            }
            a = b;
        }
        path
    }

    /// Gates each run `[B, I, …]` by its exact marginal posterior.
    pub fn gated_bio(&self, emissions: &[Vec<f64>], floor: f64) -> Vec<usize> {
        let mut path = self.viterbi(emissions);
        if path.is_empty() {
            return path;
        }
        let Some(post) = self.posteriors(emissions) else {
            return vec![0; path.len()];
        };
        let mut a = 0;
        while a < path.len() {
            if path[a].is_multiple_of(2) {
                path[a] = 0;
                a += 1;
                continue;
            }
            let inside = path[a] + 1;
            let mut b = a + 1;
            let mut internal = 0.0;
            while b < path.len() && path[b] == inside {
                internal += self.trans[path[b - 1]][inside] + emissions[b][inside];
                b += 1;
            }
            // The run must stop at `b`: paths that continue it do not count.
            let last = path[b - 1];
            let exit = if b == path.len() {
                self.end[last]
            } else {
                lse(self
                    .states()
                    .filter(|&j| j != inside)
                    .map(|j| self.trans[last][j] + emissions[b][j] + post.beta[b][j]))
            };
            let mass = post.alpha[a][path[a]] + internal + exit;
            if libm::exp(mass - post.z) < floor {
                path[a..b].fill(0);
            }
            a = b;
        }
        path
    }
}

fn begins(j: usize) -> bool {
    matches!(j, 0 | 1 | 3 | 4 | 7 | 8 | 11)
}

fn action_allowed(from: usize, to: usize) -> bool {
    match from {
        4 | 5 => matches!(to, 5 | 6),
        8 | 9 => matches!(to, 9 | 10),
        11 | 12 => matches!(to, 12 | 13),
        1 | 2 => to == 2 || begins(to),
        13 | 14 => to == 14 || begins(to),
        _ => begins(to),
    }
}

/// The learned CRF of the actions with its fixed structure and a bias for leaving KEEP.
pub(crate) fn action_crf(weights: &Crf, keep_bias: f64) -> Crf {
    let bias = |applies: bool| if applies { keep_bias } else { 0.0 };
    Crf {
        start: (0..15)
            .map(|j| {
                if begins(j) {
                    weights.start[j] - bias(j != 0)
                } else {
                    NEG
                }
            })
            .collect(),
        end: (0..15)
            .map(|j| {
                if matches!(j, 4 | 5 | 8 | 9 | 11 | 12) {
                    NEG
                } else {
                    weights.end[j]
                }
            })
            .collect(),
        trans: (0..15)
            .map(|i| {
                (0..15)
                    .map(|j| {
                        if action_allowed(i, j) {
                            weights.trans[i][j] - bias(i == 0 && j != 0)
                        } else {
                            NEG
                        }
                    })
                    .collect()
            })
            .collect(),
    }
}

/// A BIO CRF without weights: an inside tag only follows its own begin or inside tag.
pub(crate) fn span_crf() -> Crf {
    let inside = |j: usize| j >= 2 && j.is_multiple_of(2);
    let allowed = |ok: bool| if ok { 0.0 } else { NEG };
    Crf {
        start: (0..11).map(|j| allowed(!inside(j))).collect(),
        end: vec![0.0; 11],
        trans: (0..11)
            .map(|i| {
                (0..11)
                    .map(|j| allowed(!inside(j) || i == j || i + 1 == j))
                    .collect()
            })
            .collect(),
    }
}
