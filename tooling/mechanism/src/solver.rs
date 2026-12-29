//! Finds positions of the joints that keep all links rigid.
//!
//! This is geometry without forces. It tells whether a mechanism can be
//! assembled, how it can move, and where its joints go when a motor turns.

use crate::{
    design::{Design, Ground, Position, distance},
    hinge::{EXACT, Hinge},
    mesh::{Bar, Mesh, OnBar, Track, base_of_link, direction, off_rack, turn_of},
};

const MOST_ROUNDS: usize = 60;
/// How far joints may be apart, as a share of the size of the mechanism.
const TOLERANCE: f64 = 1e-10;
/// Equations that say the same twice need this much slack to be solved.
const SLACK: f64 = 1e-13;
/// Directions that are this close count as the same.
const SAME_DIRECTION: f64 = 1e-7;
/// The largest turn of a motor that is solved in one step.
const LARGEST_TURN: f64 = 3_f64.to_radians();

enum Rule {
    /// Two joints keep their distance.
    Distance(usize, usize, f64),
    /// A joint keeps its place on a link, which the first two joints carry. The
    /// numbers are its place along the line between them and across it.
    Carried(usize, [usize; 2], [f64; 2]),
    /// A joint stays at a point.
    At(usize, Position),
    /// A joint stays on the line through a point across this direction.
    OnLine(usize, Position, [f64; 2]),
    /// The teeth of two wheels stay together. The pairs of joints show how the
    /// wheels turn; a wheel without one is on the ground.
    Meshed(Mesh, [Option<[usize; 2]>; 2]),
    /// A roller stays on a cam, which turns with the pair of joints.
    Tracked(Track, [usize; 2]),
    /// The teeth of a wheel, which turns with the pair of joints, stay on a bar.
    Racked(Bar, [usize; 2]),
}

/// One equation: how far it is off, and how each joint changes that.
struct Equation {
    error: f64,
    slopes: Vec<(usize, [f64; 2])>,
}

pub struct Rules {
    rules: Vec<Rule>,
    /// The positions at which the teeth of all wheels fit.
    start: Vec<Position>,
    count: usize,
    size: f64,
}

/// A point of a link, as `Rule::Carried` describes it.
#[derive(Clone, Copy, Debug)]
pub struct Grip {
    pub base: [usize; 2],
    pub place: [f64; 2],
}

impl Grip {
    pub fn new(base: [usize; 2], at: Position, joints: &[Position]) -> Self {
        let [one, other] = base.map(|index| joints[index]);
        let along = [other[0] - one[0], other[1] - one[1]];
        let from = [at[0] - one[0], at[1] - one[1]];
        let square = (along[0] * along[0] + along[1] * along[1]).max(f64::MIN_POSITIVE);
        let place = [
            (from[0] * along[0] + from[1] * along[1]) / square,
            (along[0] * from[1] - along[1] * from[0]) / square,
        ];
        Self { base, place }
    }

    pub fn position(&self, joints: &[Position]) -> Position {
        let [one, other] = self.base.map(|index| joints[index]);
        let along = [other[0] - one[0], other[1] - one[1]];
        [
            one[0] + self.place[0] * along[0] - self.place[1] * along[1],
            one[1] + self.place[0] * along[1] + self.place[1] * along[0],
        ]
    }

    /// How the joints that carry the point move it, along x and along y.
    fn slopes(&self) -> [[(usize, [f64; 2]); 2]; 2] {
        let [one, other] = self.base;
        let [along, across] = self.place;
        [
            [(one, [1. - along, across]), (other, [along, -across])],
            [(one, [-across, 1. - along]), (other, [across, along])],
        ]
    }
}

/// The two joints of a link that are farthest apart carry the others.
pub fn base_of(joints: &[usize], positions: &[Position]) -> Option<[usize; 2]> {
    let pairs = joints
        .iter()
        .enumerate()
        .flat_map(|(count, one)| joints[count + 1..].iter().map(move |other| [*one, *other]));
    pairs.max_by(|one, other| {
        let length = |pair: &[usize; 2]| distance(positions[pair[0]], positions[pair[1]]);
        length(one).total_cmp(&length(other))
    })
}

pub fn size_of(positions: &[Position]) -> f64 {
    let side = |axis: usize| {
        let values = positions.iter().map(|position| position[axis]);
        values.clone().fold(f64::MIN, f64::max) - values.fold(f64::MAX, f64::min)
    };
    side(0).hypot(side(1)).max(1.)
}

impl Rules {
    /// What holds the joints of a design together at any time.
    pub fn of(design: &Design) -> Self {
        let mut rules = Self::without_link(design, None);
        let base = |link: usize| base_of_link(design, link, &rules.start);
        let mut added = Vec::new();
        for gears in &design.gears {
            let mesh = Mesh::of(design, gears);
            added.extend(mesh.map(|mesh| {
                let bases = mesh.links.map(|link| link.and_then(base));
                Rule::Meshed(mesh, bases)
            }));
        }
        for cam in &design.cams {
            let track = Track::of(design, cam);
            added.extend(track.and_then(|track| {
                let base = base(track.link)?;
                Some(Rule::Tracked(track, base))
            }));
        }
        for rack in &design.racks {
            let bar = Bar::of(design, rack);
            added.extend(bar.and_then(|bar| {
                let base = base(bar.links[0])?;
                Some(Rule::Racked(bar, base))
            }));
        }
        rules.rules.extend(added);
        rules
    }

    /// The rules of the links alone, whose teeth fit wherever they start.
    fn without_link(design: &Design, left_out: Option<u32>) -> Self {
        let positions = design.positions();
        let mut rules = Vec::new();
        for (index, joint) in design.joints.iter().enumerate() {
            match joint.ground {
                Ground::Free => {}
                Ground::Fixed => rules.push(Rule::At(index, joint.at)),
                Ground::Slider { angle } => {
                    let (sine, cosine) = angle.to_radians().sin_cos();
                    rules.push(Rule::OnLine(index, joint.at, [-sine, cosine]));
                }
            }
        }
        let kept = |link: &&crate::design::Link| Some(link.id) != left_out;
        for link in design.links.iter().filter(kept) {
            let joints = design.indices(&link.joints);
            let Some(base) = base_of(&joints, &positions) else {
                continue;
            };
            let length = distance(positions[base[0]], positions[base[1]]);
            rules.push(Rule::Distance(base[0], base[1], length));
            for joint in joints.into_iter().filter(|joint| !base.contains(joint)) {
                let grip = Grip::new(base, positions[joint], &positions);
                rules.push(Rule::Carried(joint, base, grip.place));
            }
        }
        Self {
            rules,
            count: positions.len(),
            size: size_of(&positions),
            start: positions,
        }
    }

    /// The equations at these positions. The wheels got there from `before`,
    /// where all rules held, so that no tooth is skipped.
    fn equations(&self, joints: &[Position], before: &[Position]) -> Vec<Equation> {
        let mut equations = Vec::new();
        for rule in &self.rules {
            match rule {
                &Rule::Distance(one, other, length) => {
                    let along = [0, 1].map(|axis| joints[other][axis] - joints[one][axis]);
                    let actual = along[0].hypot(along[1]).max(f64::MIN_POSITIVE);
                    let [x, y] = along.map(|side| side / actual);
                    equations.push(Equation {
                        error: actual - length,
                        slopes: vec![(one, [-x, -y]), (other, [x, y])],
                    });
                }
                &Rule::Carried(joint, base, place) => {
                    let grip = Grip { base, place };
                    let at = grip.position(joints);
                    for (axis, slopes) in grip.slopes().into_iter().enumerate() {
                        let mut own = [0.; 2];
                        own[axis] = -1.;
                        let mut slopes = slopes.to_vec();
                        slopes.push((joint, own));
                        equations.push(Equation {
                            error: at[axis] - joints[joint][axis],
                            slopes,
                        });
                    }
                }
                &Rule::At(joint, at) => {
                    for axis in [0, 1] {
                        let mut slope = [0.; 2];
                        slope[axis] = 1.;
                        equations.push(Equation {
                            error: joints[joint][axis] - at[axis],
                            slopes: vec![(joint, slope)],
                        });
                    }
                }
                &Rule::OnLine(joint, at, normal) => {
                    let from = [0, 1].map(|axis| joints[joint][axis] - at[axis]);
                    equations.push(Equation {
                        error: from[0] * normal[0] + from[1] * normal[1],
                        slopes: vec![(joint, normal)],
                    });
                }
                Rule::Meshed(mesh, bases) => {
                    let apart = |from: &[Position], to: &[Position]| {
                        let turn = |base: [usize; 2]| turn_of(base, from, to);
                        mesh.apart(bases.map(|base| base.map_or(0., turn)), turn(mesh.centers))
                    };
                    let missing = mesh.to_nearest(apart(&self.start, before));
                    let [first, second] = mesh.reaches;
                    let mut slopes = turning(mesh.centers, joints, second - first);
                    for (base, reach) in bases.iter().zip([first, -second]) {
                        if let Some(base) = base {
                            slopes.extend(turning(*base, joints, reach));
                        }
                    }
                    equations.push(Equation {
                        error: missing + apart(before, joints),
                        slopes,
                    });
                }
                Rule::Racked(bar, base) => {
                    let apart = |from: &[Position], to: &[Position]| {
                        let turn = turn_of(*base, from, to) - turn_of(bar.ends, from, to);
                        bar.apart(turn, bar.seen(to).along)
                    };
                    let missing = bar.to_nearest(apart(&self.start, before));
                    let along = bar.seen(before).along;
                    let OnBar { way, height, .. } = bar.seen(joints);
                    // A turn of the bar also moves the wheel along it, and by as
                    // much as the teeth go back.
                    let mut slopes = turning(*base, joints, height);
                    slopes.push((bar.center, way));
                    slopes.push((bar.ends[0], way.map(|side| -side)));
                    equations.push(Equation {
                        error: missing + apart(before, joints) - bar.apart(0., along),
                        slopes,
                    });
                }
                Rule::Tracked(track, base) => {
                    let ends = [track.center, track.follower];
                    let [center, follower] = ends.map(|joint| joints[joint]);
                    let toward = direction(center, follower);
                    let turn = turn_of(*base, &self.start, joints);
                    let [wanted, slope, _] = track.distance(track.place(toward, turn));
                    let (sine, cosine) = toward.sin_cos();
                    let mut slopes = vec![
                        (track.center, [-cosine, -sine]),
                        (track.follower, [cosine, sine]),
                    ];
                    slopes.extend(turning(ends, joints, slope));
                    slopes.extend(turning(*base, joints, -slope));
                    equations.push(Equation {
                        error: distance(center, follower) - wanted,
                        slopes,
                    });
                }
            }
        }
        equations
    }

    /// Moves joints as little as possible until all rules hold.
    pub fn solve(&self, start: &[Position]) -> Option<Vec<Position>> {
        self.solve_from(start, start)
    }

    /// The same from a guess of where the joints go from `before`.
    fn solve_from(&self, before: &[Position], guess: &[Position]) -> Option<Vec<Position>> {
        let mut joints = guess.to_vec();
        for _ in 0..MOST_ROUNDS {
            let equations = self.equations(&joints, before);
            let worst = equations
                .iter()
                .fold(0_f64, |worst, equation| worst.max(equation.error.abs()));
            if !worst.is_finite() {
                return None;
            }
            if worst <= TOLERANCE * self.size {
                return Some(joints);
            }
            let errors = equations.iter().map(|equation| equation.error).collect();
            for (joint, step) in joints.iter_mut().zip(self.answer(&equations, errors)?) {
                joint[0] -= step[0];
                joint[1] -= step[1];
            }
        }
        None
    }

    /// The smallest move of the joints that changes the equations this much.
    fn answer(&self, equations: &[Equation], errors: Vec<f64>) -> Option<Vec<Position>> {
        let mut rows = vec![vec![0.; self.count * 2]; equations.len()];
        for (row, equation) in rows.iter_mut().zip(equations) {
            for (joint, slope) in &equation.slopes {
                row[joint * 2] += slope[0];
                row[joint * 2 + 1] += slope[1];
            }
        }
        let product = |one: &[f64], other: &[f64]| -> f64 {
            one.iter().zip(other).map(|(one, other)| one * other).sum()
        };
        let mut squares: Vec<Vec<f64>> = rows
            .iter()
            .map(|one| rows.iter().map(|other| product(one, other)).collect())
            .collect();
        for (index, row) in squares.iter_mut().enumerate() {
            row[index] += SLACK * row[index].max(1.);
        }
        let shares = eliminate(squares, errors)?;
        let mut moves = vec![[0.; 2]; self.count];
        for (row, share) in rows.iter().zip(shares) {
            for (joint, step) in moves.iter_mut().enumerate() {
                step[0] += row[joint * 2] * share;
                step[1] += row[joint * 2 + 1] * share;
            }
        }
        Some(moves)
    }

    /// In how many ways the joints that are on a link can move from here.
    pub fn freedom(&self, joints: &[Position], design: &Design) -> usize {
        let is_used = |id: u32| design.links_at(id).next().is_some();
        let used: Vec<_> = design
            .joints
            .iter()
            .map(|joint| is_used(joint.id))
            .collect();
        let mut directions: Vec<Vec<f64>> = Vec::new();
        for equation in self.equations(joints, joints) {
            if !equation.slopes.iter().all(|(joint, _)| used[*joint]) {
                continue;
            }
            let mut row = vec![0.; self.count * 2];
            for (joint, slope) in &equation.slopes {
                row[joint * 2] += slope[0];
                row[joint * 2 + 1] += slope[1];
            }
            let length = |row: &[f64]| row.iter().map(|side| side * side).sum::<f64>().sqrt();
            let before = length(&row);
            // Twice, because rounding leaves some of the other directions.
            for _ in 0..2 {
                for other in &directions {
                    let share: f64 = row.iter().zip(other).map(|(one, two)| one * two).sum();
                    row.iter_mut()
                        .zip(other)
                        .for_each(|(side, other)| *side -= share * other);
                }
            }
            let left = length(&row);
            if left > SAME_DIRECTION * before {
                row.iter_mut().for_each(|side| *side /= left);
                directions.push(row);
            }
        }
        2 * used.iter().filter(|is_used| **is_used).count() - directions.len()
    }

    /// Pulls a point of a link towards a target as far as the links allow.
    pub fn pull(&self, start: &[Position], grip: Grip, target: Position) -> Vec<Position> {
        let mut joints = start.to_vec();
        let longest = self.size / 20.;
        for _ in 0..MOST_ROUNDS {
            let at = grip.position(&joints);
            let missing = [target[0] - at[0], target[1] - at[1]];
            let far = missing[0].hypot(missing[1]);
            if far < self.size * 1e-6 {
                break;
            }
            let mut wish = vec![0.; self.count * 2];
            let mut weight = 0.;
            for (axis, slopes) in grip.slopes().into_iter().enumerate() {
                for (joint, slope) in slopes {
                    for side in [0, 1] {
                        wish[joint * 2 + side] += slope[side] * missing[axis];
                        weight += slope[side] * slope[side] / 2.;
                    }
                }
            }
            let share = (longest / far).min(1.) / weight.max(1e-9);
            wish.iter_mut().for_each(|side| *side *= share);
            let equations = self.equations(&joints, &joints);
            let changes = equations
                .iter()
                .map(|equation| {
                    let change = |(joint, slope): &(usize, [f64; 2])| {
                        wish[joint * 2] * slope[0] + wish[joint * 2 + 1] * slope[1]
                    };
                    equation.slopes.iter().map(change).sum()
                })
                .collect();
            let Some(held) = self.answer(&equations, changes) else {
                break;
            };
            let guess: Vec<_> = joints
                .iter()
                .enumerate()
                .map(|(joint, at)| {
                    [0, 1].map(|side| at[side] + wish[joint * 2 + side] - held[joint][side])
                })
                .collect();
            let Some(next) = self.solve_from(&joints, &guess) else {
                break;
            };
            let after = grip.position(&next);
            if distance(after, target) > far - self.size * 1e-9 {
                break;
            }
            joints = next;
        }
        joints
    }
}

/// How two joints change the direction from one to the other, times a factor.
fn turning([one, other]: [usize; 2], joints: &[Position], factor: f64) -> Vec<(usize, [f64; 2])> {
    let along = [0, 1].map(|axis| joints[other][axis] - joints[one][axis]);
    let square = (along[0] * along[0] + along[1] * along[1]).max(f64::MIN_POSITIVE);
    let slope = [-along[1], along[0]].map(|side| side * factor / square);
    vec![(one, slope.map(|side| -side)), (other, slope)]
}

/// Solves linear equations, with the largest numbers first.
fn eliminate(mut rows: Vec<Vec<f64>>, mut right: Vec<f64>) -> Option<Vec<f64>> {
    let count = rows.len();
    for column in 0..count {
        let largest = (column..count).max_by(|one, other| {
            rows[*one][column]
                .abs()
                .total_cmp(&rows[*other][column].abs())
        })?;
        rows.swap(column, largest);
        right.swap(column, largest);
        let (done, rest) = rows.split_at_mut(column + 1);
        let row = &done[column];
        if row[column] == 0. || !row[column].is_finite() {
            return None;
        }
        for (offset, other) in rest.iter_mut().enumerate() {
            let share = other[column] / row[column];
            for (side, own) in other[column..].iter_mut().zip(&row[column..]) {
                *side -= share * own;
            }
            right[column + 1 + offset] -= share * right[column];
        }
    }
    for column in (0..count).rev() {
        let known: f64 = (column + 1..count)
            .map(|other| rows[column][other] * right[other])
            .sum();
        right[column] = (right[column] - known) / rows[column][column];
    }
    Some(right)
}

/// Follows a mechanism while its motors turn, from the start of the design.
pub struct Drive<'a> {
    design: &'a Design,
    rules: Rules,
    fixed_rules: usize,
    /// The joint and the angle at which each motor began.
    motors: Vec<(usize, usize, f64, f64)>,
    pub joints: Vec<Position>,
    last: Vec<Position>,
    turns: Vec<f64>,
    /// The joints with limits that no motor turns.
    stops: Vec<Hinge>,
}

impl<'a> Drive<'a> {
    pub fn new(design: &'a Design) -> Self {
        let rules = Rules::of(design);
        let joints = design.positions();
        let motors = design
            .motors()
            .filter_map(|(joint, motor)| {
                let link = design.indices(&design.link(motor.link)?.joints);
                let far = link.into_iter().max_by(|one, other| {
                    let length = |index: usize| distance(joints[joint], joints[index]);
                    length(*one).total_cmp(&length(*other))
                })?;
                let along = [0, 1].map(|axis| joints[far][axis] - joints[joint][axis]);
                let angle = along[1].atan2(along[0]);
                Some((joint, far, angle, along[0].hypot(along[1])))
            })
            .collect::<Vec<_>>();
        Self {
            design,
            fixed_rules: rules.rules.len(),
            rules,
            turns: vec![0.; motors.len()],
            stops: Hinge::all(design)
                .filter(|hinge| hinge.limits.is_some() && !hinge.is_driven)
                .collect(),
            motors,
            last: joints.clone(),
            joints,
        }
    }

    /// Goes on from positions that the links allow, at these turns.
    pub fn resume(design: &'a Design, joints: &[Position], turns: &[f64]) -> Self {
        let mut drive = Self::new(design);
        drive.joints = joints.to_vec();
        drive.last = joints.to_vec();
        drive.turns = turns.to_vec();
        drive
    }

    /// Turns the motors to these angles, in radians from the start. Returns
    /// whether the links allow it; if not, the joints stay where they were.
    pub fn turn_to(&mut self, targets: &[f64]) -> bool {
        let farthest = self
            .turns
            .iter()
            .zip(targets)
            .fold(0_f64, |far, (turn, target)| far.max((target - turn).abs()));
        let steps = (farthest / LARGEST_TURN).ceil().max(1.);
        let before = self.turns.clone();
        (1..=steps as usize).all(|step| {
            let share = step as f64 / steps;
            let turns: Vec<_> = before
                .iter()
                .zip(targets)
                .map(|(from, to)| from + (to - from) * share)
                .collect();
            self.step_to(turns)
        })
    }

    fn step_to(&mut self, turns: Vec<f64>) -> bool {
        self.rules.rules.truncate(self.fixed_rules);
        for ((joint, far, angle, length), turn) in self.motors.iter().zip(&turns) {
            let (sine, cosine) = (angle + turn).sin_cos();
            let center = self.design.joints[*joint].at;
            let at = [center[0] + length * cosine, center[1] + length * sine];
            self.rules.rules.push(Rule::At(*far, at));
        }
        // Going on in the same direction finds the way through positions where
        // the links are in line and could turn either way.
        let onward: Vec<_> = self
            .joints
            .iter()
            .zip(&self.last)
            .map(|(now, last)| [0, 1].map(|axis| 2. * now[axis] - last[axis]))
            .collect();
        let found = self.rules.solve_from(&self.joints, &onward);
        let Some(next) = found.or_else(|| self.rules.solve(&self.joints)) else {
            return false;
        };
        let is_within = self.stops.iter().all(|hinge| hinge.is_within(&next, EXACT));
        if !is_within || off_rack(self.design, &next).is_some() {
            return false;
        }
        self.last = std::mem::replace(&mut self.joints, next);
        self.turns = turns;
        true
    }
}

/// Gives a link other lengths between its joints while all others keep theirs.
/// Each length is between two of its joints.
pub fn with_lengths(
    design: &Design,
    link: u32,
    lengths: &[(usize, usize, f64)],
) -> Option<Vec<Position>> {
    const STEPS: usize = 20;
    let mut rules = Rules::without_link(design, Some(link));
    let others = rules.rules.len();
    let mut joints = design.positions();
    let before: Vec<_> = lengths
        .iter()
        .map(|(one, other, _)| distance(joints[*one], joints[*other]))
        .collect();
    for step in 1..=STEPS {
        let share = step as f64 / STEPS as f64;
        rules.rules.truncate(others);
        for ((one, other, length), before) in lengths.iter().zip(&before) {
            let length = before + (length - before) * share;
            rules.rules.push(Rule::Distance(*one, *other, length));
        }
        joints = rules.solve(&joints)?;
    }
    Some(joints)
}
