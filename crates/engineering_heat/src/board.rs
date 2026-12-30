use crate::cooling::{Air, Surface, Surroundings};

/// Each cell knows its copper on this many lines across it and along it, so
/// that a gap between two tracks still keeps the heat apart.
pub const FINE: usize = 4;

const COPPER: f64 = 390.;
/// Glass and resin, along the board and through it.
const LAMINATE_ALONG: f64 = 0.8;
const LAMINATE_THROUGH: f64 = 0.3;
/// The share of the heat that may still go nowhere at the end.
const CLOSE_ENOUGH: f64 = 1e-5;
/// How much closer one round has to come before the cooling is looked up again.
const ROUND: f64 = 1e-2;
const MOST_ROUNDS: usize = 40;
const MOST_STEPS: usize = 6000;

pub struct BoardLayer {
    /// In metres.
    pub thickness: f64,
    /// Whether there is copper, for each of the fine places, row by row.
    pub copper: Vec<bool>,
}

/// A circuit board as cells of one size. Lengths are in metres.
pub struct Board {
    pub columns: usize,
    pub rows: usize,
    pub cell: f64,
    /// Whether a cell is on the board.
    pub inside: Vec<bool>,
    /// From the top to the bottom.
    pub layers: Vec<BoardLayer>,
    /// The laminate between two layers of copper.
    pub gaps: Vec<f64>,
    /// The metal in the holes of each cell: its conductivity times its area,
    /// in W·m/K.
    pub holes: Vec<f64>,
}

/// The heat that goes into a cell, in W.
#[derive(Clone, Copy, Debug)]
pub struct Heated {
    pub layer: usize,
    pub cell: usize,
    pub heat: f64,
}

pub struct Solution {
    /// The temperature of each cell of each layer, in °C.
    pub layers: Vec<Vec<f64>>,
    /// The air beside the board.
    pub air: Air,
    /// What the board gives off, in W, which has to be what goes in.
    pub lost: f64,
}

/// The conductances between the cells, in W/K.
struct Links {
    along: Vec<Vec<f64>>,
    across: Vec<Vec<f64>>,
    through: Vec<Vec<f64>>,
}

impl Board {
    fn cells(&self) -> usize {
        self.columns * self.rows
    }

    pub fn is_valid(&self) -> bool {
        let fine = self.cells() * FINE * FINE;
        self.cells() > 0
            && self.cell > 0.
            && self.inside.len() == self.cells()
            && self.holes.len() == self.cells()
            && !self.layers.is_empty()
            && self.gaps.len() + 1 == self.layers.len()
            && self.gaps.iter().all(|gap| *gap > 0.)
            && self.layers.iter().all(|layer| layer.copper.len() == fine)
            && self.inside.iter().any(|is_inside| *is_inside)
    }

    fn links(&self) -> Links {
        let (columns, rows) = (self.columns, self.rows);
        let fine_columns = columns * FINE;
        let laminate = |layer: usize| {
            let above = layer.checked_sub(1).and_then(|gap| self.gaps.get(gap));
            let below = self.gaps.get(layer);
            above.into_iter().chain(below).sum::<f64>() / 2. * LAMINATE_ALONG
        };
        let mut links = Links {
            along: Vec::new(),
            across: Vec::new(),
            through: Vec::new(),
        };
        for (index, layer) in self.layers.iter().enumerate() {
            let bare = laminate(index);
            let covered = bare + layer.thickness * COPPER;
            let sheet = |row: usize, column: usize| {
                if layer.copper[row * fine_columns + column] {
                    1. / covered
                } else {
                    1. / bare
                }
            };
            let mut along = vec![0.; self.cells()];
            let mut across = vec![0.; self.cells()];
            for row in 0..rows {
                for column in 0..columns {
                    let cell = row * columns + column;
                    if !self.inside[cell] {
                        continue;
                    }
                    // Between two middles the heat passes one place after the
                    // other, on lines that lie side by side.
                    let half = FINE / 2;
                    if column + 1 < columns && self.inside[cell + 1] {
                        let lines = (0..FINE).map(|line| {
                            let start = column * FINE + half;
                            let places = start..start + FINE;
                            let resistance: f64 =
                                places.map(|place| sheet(row * FINE + line, place)).sum();
                            1. / resistance
                        });
                        along[cell] = lines.sum();
                    }
                    if row + 1 < rows && self.inside[cell + columns] {
                        let lines = (0..FINE).map(|line| {
                            let start = row * FINE + half;
                            let places = start..start + FINE;
                            let resistance: f64 =
                                places.map(|place| sheet(place, column * FINE + line)).sum();
                            1. / resistance
                        });
                        across[cell] = lines.sum();
                    }
                }
            }
            links.along.push(along);
            links.across.push(across);
        }
        let area = self.cell * self.cell;
        for gap in &self.gaps {
            let through = self.inside.iter().zip(&self.holes);
            let through = through.map(|(is_inside, metal)| {
                if *is_inside {
                    (LAMINATE_THROUGH * area + metal) / gap
                } else {
                    0.
                }
            });
            links.through.push(through.collect());
        }
        links
    }

    /// The temperatures once nothing changes any more, of a board that stands or
    /// lies. The cooling is that of the formulas times a factor.
    pub fn solve(
        &self,
        heated: &[Heated],
        surroundings: &Surroundings,
        is_upright: bool,
        cooling: f64,
        start: Option<&Solution>,
    ) -> Option<Solution> {
        if !self.is_valid() {
            return None;
        }
        let (cells, count) = (self.cells(), self.layers.len());
        let total: f64 = heated.iter().map(|heated| heated.heat).sum();
        let air = surroundings.air(total, cooling);
        let mut sources = vec![0.; cells * count];
        for &Heated { layer, cell, heat } in heated {
            if layer >= count || !*self.inside.get(cell)? {
                return None;
            }
            sources[layer * cells + cell] += heat;
        }

        let links = self.links();
        let [length, width] = [self.columns, self.rows].map(|count| count as f64 * self.cell);
        let (long, short) = (length.max(width), length.min(width));
        let faces = if is_upright {
            let upright = Surface::Upright {
                height: width,
                length: long,
            };
            [upright, upright]
        } else {
            [Surface::up(long, short), Surface::down(long, short)]
        };
        let area = self.cell * self.cell;
        // A table is enough: the cooling changes slowly with the temperature.
        let film = |face: usize, above: f64| {
            let warm = air.temperature + above;
            cooling * surroundings.film(faces[face], warm, air) + surroundings.radiation(warm, air)
        };

        // The temperatures above the air.
        let mut above = match start.filter(|start| start.layers.len() == count) {
            Some(start) => {
                let warm = start.layers.iter().flatten();
                warm.map(|warm| warm - air.temperature).collect()
            }
            None => {
                let area = 2. * area * self.inside.iter().filter(|inside| **inside).count() as f64;
                vec![total / (area * 10.); cells * count]
            }
        };
        let last = (count - 1) * cells;
        let mut losses = vec![0.; cells * count];
        let mut slopes = losses.clone();
        for _ in 0..MOST_ROUNDS {
            losses.fill(0.);
            slopes.fill(0.);
            for (face, first) in [(0, 0), (1, last)] {
                let tabled = Tabled::new(&above[first..first + cells], |above| film(face, above));
                for cell in (0..cells).filter(|cell| self.inside[*cell]) {
                    let above = above[first + cell];
                    let (film, change) = tabled.at(above);
                    losses[first + cell] += area * film;
                    // A slope of zero or less would have no single answer.
                    slopes[first + cell] += area * (film + above * change).max(film / 3.);
                }
            }
            if self.step_to_balance(&links, [&losses, &slopes], &sources, &mut above) {
                break;
            }
        }
        let lost = above.iter().zip(&losses).map(|(above, loss)| above * loss);
        Some(Solution {
            lost: lost.sum(),
            layers: above
                .chunks(cells)
                .map(|layer| layer.iter().map(|above| above + air.temperature).collect())
                .collect(),
            air,
        })
    }

    /// One step of Newton's method, with conjugate gradients. The losses are for
    /// each degree above the air, and the slopes for each more. Returns whether
    /// the temperatures were in balance before.
    fn step_to_balance(
        &self,
        links: &Links,
        [losses, slopes]: [&[f64]; 2],
        sources: &[f64],
        above: &mut [f64],
    ) -> bool {
        let (cells, columns) = (self.cells(), self.columns);
        let mut diagonal = slopes.to_vec();
        for (layer, (along, across)) in links.along.iter().zip(&links.across).enumerate() {
            let own = &mut diagonal[layer * cells..(layer + 1) * cells];
            for (link, step) in [(along, 1), (across, columns)] {
                for cell in 0..cells.saturating_sub(step) {
                    own[cell] += link[cell];
                    own[cell + step] += link[cell];
                }
            }
        }
        for (gap, through) in links.through.iter().enumerate() {
            for (cell, link) in through.iter().enumerate() {
                diagonal[gap * cells + cell] += link;
                diagonal[(gap + 1) * cells + cell] += link;
            }
        }
        let apply = |from: &[f64], to: &mut [f64]| {
            for ((to, from), own) in to.iter_mut().zip(from).zip(&diagonal) {
                *to = own * from;
            }
            for (layer, (along, across)) in links.along.iter().zip(&links.across).enumerate() {
                let from = &from[layer * cells..(layer + 1) * cells];
                let to = &mut to[layer * cells..(layer + 1) * cells];
                for (link, step) in [(along, 1), (across, columns)] {
                    for cell in 0..cells.saturating_sub(step) {
                        to[cell] -= link[cell] * from[cell + step];
                        to[cell + step] -= link[cell] * from[cell];
                    }
                }
            }
            for (gap, through) in links.through.iter().enumerate() {
                let (upper, lower) = (gap * cells, (gap + 1) * cells);
                for (cell, link) in through.iter().enumerate() {
                    to[upper + cell] -= link * from[lower + cell];
                    to[lower + cell] -= link * from[upper + cell];
                }
            }
        };
        let dot = |one: &[f64], other: &[f64]| -> f64 {
            one.iter().zip(other).map(|(one, other)| one * other).sum()
        };
        let scaled = |residual: &[f64], to: &mut [f64]| {
            for ((to, residual), own) in to.iter_mut().zip(residual).zip(&diagonal) {
                *to = if *own > 0. { residual / own } else { 0. };
            }
        };

        // Cells beside the board have no links, and stay as warm as the air.
        for (above, own) in above.iter_mut().zip(&diagonal) {
            if *own <= 0. {
                *above = 0.;
            }
        }
        let mut applied = vec![0.; above.len()];
        apply(above, &mut applied);
        let mut residual = sources.to_vec();
        for (index, residual) in residual.iter_mut().enumerate() {
            let lost = (losses[index] - slopes[index]) * above[index];
            *residual -= applied[index] + lost;
        }
        let mut better = vec![0.; above.len()];
        scaled(&residual, &mut better);
        let mut direction = better.clone();
        let mut size = dot(&residual, &better);
        let mut scaled_sources = vec![0.; sources.len()];
        scaled(sources, &mut scaled_sources);
        let close_enough = CLOSE_ENOUGH * CLOSE_ENOUGH * dot(sources, &scaled_sources);
        if size <= close_enough {
            return true;
        }
        let wanted = (size * ROUND * ROUND).max(close_enough / 4.);
        for _ in 0..MOST_STEPS {
            if size <= wanted {
                break;
            }
            apply(&direction, &mut applied);
            let step = size / dot(&direction, &applied);
            for (above, direction) in above.iter_mut().zip(&direction) {
                *above += step * direction;
            }
            for (residual, applied) in residual.iter_mut().zip(&applied) {
                *residual -= step * applied;
            }
            scaled(&residual, &mut better);
            let next = dot(&residual, &better);
            let share = next / size;
            size = next;
            for (direction, better) in direction.iter_mut().zip(&better) {
                *direction = better + share * *direction;
            }
        }
        false
    }
}

/// A function between the least and the most of some values.
struct Tabled {
    least: f64,
    step: f64,
    values: Vec<f64>,
}

impl Tabled {
    const STEPS: usize = 64;

    fn new(places: &[f64], function: impl Fn(f64) -> f64) -> Self {
        let least = places.iter().copied().fold(f64::INFINITY, f64::min);
        let most = places.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let step = ((most - least) / Self::STEPS as f64).max(1e-6);
        let values = (0..=Self::STEPS + 1).map(|index| function(least + index as f64 * step));
        Self {
            least,
            step,
            values: values.collect(),
        }
    }

    /// The value at a place, and how it changes there.
    fn at(&self, place: f64) -> (f64, f64) {
        let place = ((place - self.least) / self.step).max(0.);
        let index = (place as usize).min(Self::STEPS);
        let share = (place - index as f64).min(1.);
        let change = self.values[index + 1] - self.values[index];
        (self.values[index] + change * share, change / self.step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooling::Flow;

    fn board(columns: usize, rows: usize, cell: f64, copper: bool) -> Board {
        let layer = || BoardLayer {
            thickness: 35e-6,
            copper: vec![copper; columns * rows * FINE * FINE],
        };
        Board {
            columns,
            rows,
            cell,
            inside: vec![true; columns * rows],
            layers: vec![layer(), layer()],
            gaps: vec![1.5e-3],
            holes: vec![0.; columns * rows],
        }
    }

    fn typed(film: f64) -> Surroundings {
        Surroundings {
            flow: Flow::Typed,
            film,
            ..Surroundings::default()
        }
    }

    fn is_near(value: f64, wanted: f64, share: f64) {
        assert!(
            (value - wanted).abs() <= share * wanted.abs(),
            "{value} is not {wanted}"
        );
    }

    #[test]
    fn test_even_heat_warms_the_board_evenly() {
        let board = board(20, 10, 1e-3, false);
        let heated: Vec<_> = (0..200)
            .map(|cell| Heated {
                layer: 0,
                cell,
                heat: 0.005,
            })
            .collect();
        let solution = board.solve(&heated, &typed(10.), false, 1., None).unwrap();
        is_near(solution.lost, 1., 1e-4);
        // 5 kW/m² passes from the top into the air on both sides, in part
        // through the laminate.
        let below = 0.3 / 1.5e-3;
        let bottom = 1. / (1. / 10. + 1. / below);
        let top = 25. + 5000. / (10. + bottom);
        for warm in &solution.layers[0] {
            is_near(*warm, top, 1e-4);
        }
    }

    #[test]
    fn test_a_strip_of_copper_is_a_fin() {
        // Heat at one end of a strip spreads as along a fin whose end is
        // insulated, once the holes tie both layers together.
        let mut strip = board(200, 1, 0.5e-3, true);
        strip.holes = vec![1.; 200];
        let heated = [Heated {
            layer: 0,
            cell: 0,
            heat: 0.05,
        }];
        let solution = strip.solve(&heated, &typed(15.), false, 1., None).unwrap();
        let sheet = 2. * 35e-6 * COPPER + 1.5e-3 * LAMINATE_ALONG;
        let bend = (2. * 15. / sheet).sqrt();
        let (length, width) = (0.1, 0.5e-3);
        let end = 0.05 / (sheet * width * bend * (bend * length).tanh());
        // The first middle is a quarter of a millimetre from the end.
        let at = |place: f64| 25. + end * (bend * (length - place)).cosh() / (bend * length).cosh();
        is_near(solution.layers[0][100], at(100.5 * 0.5e-3), 2e-3);
        is_near(solution.layers[1][199], at(0.1), 2e-3);
        is_near(solution.layers[0][0], at(0.25e-3), 3e-3);
    }

    #[test]
    fn test_gaps_in_the_copper_and_holes_through_it_count() {
        let warmest = |board: &Board| {
            let heated = [Heated {
                layer: 0,
                cell: 20 * 40 + 20,
                heat: 0.5,
            }];
            let solution = board
                .solve(&heated, &Surroundings::default(), false, 1., None)
                .unwrap();
            is_near(solution.lost, 0.5, 1e-3);
            solution.layers[0].iter().copied().fold(0., f64::max)
        };
        let full = board(40, 40, 1e-3, true);
        let mut cut = board(40, 40, 1e-3, true);
        // A slit of a quarter of a millimetre around the source, on top.
        for place in 0..16 {
            let (first, last) = (20 * FINE - 6, 20 * FINE + 9);
            for (row, column) in [
                (first, first + place),
                (last, first + place),
                (first + place, first),
                (first + place, last),
            ] {
                cut.layers[0].copper[row * 40 * FINE + column] = false;
            }
        }
        let mut stitched = board(40, 40, 1e-3, true);
        stitched.holes[20 * 40 + 20] = COPPER * 0.5e-6;
        let bare = board(40, 40, 1e-3, false);
        assert!(warmest(&stitched) < warmest(&full) - 0.1);
        assert!(warmest(&cut) > warmest(&full) + 3.);
        assert!(warmest(&bare) > warmest(&cut) + 50.);
    }

    #[test]
    fn test_places_beside_the_board_take_no_heat() {
        let mut board = board(10, 10, 1e-3, true);
        for row in 0..10 {
            board.inside[row * 10 + 5] = false;
        }
        let heated = |cell| {
            [Heated {
                layer: 1,
                cell,
                heat: 0.1,
            }]
        };
        let air = Surroundings::default();
        let solution = board.solve(&heated(0), &air, false, 1., None).unwrap();
        // The slot parts the board in two.
        assert!(solution.layers[0][4] > 40.);
        assert!((solution.layers[0][9] - 25.).abs() < 0.1);
        assert!(board.solve(&heated(5), &air, false, 1., None).is_none());
        let again = board
            .solve(&heated(0), &air, false, 1., Some(&solution))
            .unwrap();
        is_near(again.layers[1][0], solution.layers[1][0], 1e-3);
        let worse = board.solve(&heated(0), &air, false, 0.8, None).unwrap();
        assert!(worse.layers[1][0] > solution.layers[1][0]);
    }
}
