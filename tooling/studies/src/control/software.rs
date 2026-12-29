//! Writes a controller as source code. The code does exactly the steps of the
//! simulation.

use std::fmt::Write as _;

use super::{
    Design, ExportOption, ExportRequest, Exported, ExportedFile, Kind,
    linear::{Section, roots_text},
    mpc::{Model, ROUNDS},
    pid::Steps,
    response::waves,
};
use crate::{Result, fields::rounded, numbers::Matrix};

/// Samples for each radian of the fastest wave that the loop follows.
const SAMPLES: f64 = 20.;

/// A name that both languages accept.
fn identifier(name: &str) -> String {
    let letters = name.chars().map(|letter| {
        if letter.is_ascii_alphanumeric() {
            letter.to_ascii_lowercase()
        } else {
            '_'
        }
    });
    let name: String = letters.collect();
    if name.starts_with(|first: char| first.is_ascii_alphabetic()) {
        name
    } else {
        format!("controller_{name}")
    }
}

/// All digits, so that the code does the same as the simulation.
fn exact(value: f64) -> String {
    format!("{value:?}")
}

fn list(values: &[f64], ends: [char; 2]) -> String {
    let numbers: Vec<_> = values.iter().map(|value| exact(*value)).collect();
    format!("{}{}{}", ends[0], numbers.join(", "), ends[1])
}

fn table(matrix: &Matrix, ends: [char; 2]) -> String {
    let rows: Vec<_> = (0..matrix.rows)
        .map(|row| format!("    {}", list(matrix.row(row), ends)))
        .collect();
    format!("{}\n{},\n{}", ends[0], rows.join(",\n"), ends[1])
}

struct Prepared {
    design: Design,
    options: Vec<ExportOption>,
    notes: Vec<String>,
}

/// A computer works in steps, so a continuous controller gets a sample time.
fn prepare(design: &Design, request: &ExportRequest) -> Result<Prepared> {
    let mut design = design.clone();
    let mut notes = Vec::new();
    let mut options = Vec::new();
    if !design.is_discrete() {
        let plant = design.transfer();
        let speed = waves(&design, &plant)
            .crossover
            .unwrap_or(plant.slowest() * 2.);
        let suggested = crate::fields::parse(&rounded(1. / (SAMPLES * speed)))?;
        let sample = request.option("sample_time", suggested)?;
        design.controller.is_discrete = true;
        design.controller.sample_time = sample;
        options.push(ExportOption {
            id: "sample_time",
            name: "Sample Time (s)",
            text: rounded(sample),
        });
        notes.push(
            "A computer works in steps, so the continuous controller is made discrete.".into(),
        );
        let sensitivity = waves(&design, &plant).sensitivity;
        if !super::is_stable(&design, design.shown_duration())? {
            notes.push("With this sample time the loop is unstable. Choose a shorter one.".into());
        } else if sensitivity > 2.5 {
            notes.push(
                "With this sample time the loop is less robust. A shorter one is safer.".into(),
            );
        }
    }
    notes.push(format!(
        "Call the step every {} s, with the wanted and the measured value.",
        rounded(design.controller.sample_time)
    ));
    Ok(Prepared {
        design,
        options,
        notes,
    })
}

fn limit(value: Option<f64>, none: &str) -> String {
    value.map_or(none.into(), exact)
}

pub fn c(design: &Design, request: &ExportRequest) -> Result<Exported> {
    let Prepared {
        design,
        options,
        notes,
    } = prepare(design, request)?;
    let name = identifier(&request.name);
    let guard = name.to_uppercase();
    let sample = exact(design.controller.sample_time);
    let about = about(&design);
    let (fields, start, body) = match design.controller.kind {
        Kind::Pid => c_pid(&design),
        Kind::Mpc => c_mpc(&design)?,
        Kind::Compensator => c_sections(&design)?,
    };
    let header = format!(
        "/* {about}\n * Made by Zee. */\n\n#ifndef {guard}_H\n#define {guard}_H\n\n\
         #ifdef __cplusplus\nextern \"C\" {{\n#endif\n\n\
         /* The time between two steps, in seconds. */\n#define {guard}_SAMPLE_TIME {sample}\n\n\
         typedef struct {{\n{fields}}} {name}_state;\n\n\
         /* Call this once before the first step. */\nvoid {name}_start({name}_state *state);\n\n\
         /* Call this once in each sample time. Returns the output for the plant. */\n\
         double {name}_step({name}_state *state, double wanted, double measured);\n\n\
         #ifdef __cplusplus\n}}\n#endif\n\n#endif\n"
    );
    let lowest = limit(design.limits.lowest, "-HUGE_VAL");
    let highest = limit(design.limits.highest, "HUGE_VAL");
    let source = format!(
        "/* {about}\n * Made by Zee. */\n\n#include \"{name}.h\"\n\n#include <math.h>\n\n\
         static double limited(double value) {{\n    const double lowest = {lowest}, highest = {highest};\n    \
         return value < lowest ? lowest : value > highest ? highest : value;\n}}\n\n\
         {}",
        body.replace("NAME", &name).replace("START", &start)
    );
    Ok(Exported {
        files: vec![
            ExportedFile {
                name: format!("{name}.h"),
                text: header,
            },
            ExportedFile {
                name: format!("{name}.c"),
                text: source,
            },
        ],
        notes,
        options,
    })
}

fn about(design: &Design) -> String {
    let sample = rounded(design.controller.sample_time);
    let plant = design.transfer().text();
    let kind = match design.controller.kind {
        Kind::Pid => format!(
            "A PID controller with Kp = {}, Ki = {}, Kd = {}",
            rounded(design.controller.proportional),
            rounded(design.controller.integral),
            rounded(design.controller.derivative)
        ),
        Kind::Mpc => "A predictive controller (MPC)".into(),
        Kind::Compensator => match design.compensator() {
            Ok(compensator) => format!(
                "A controller with a gain of {}, zeros at {}, and poles at {} in {}",
                compensator.gain,
                roots_text(&compensator.zeros).replace('±', "+-"),
                roots_text(&compensator.poles).replace('±', "+-"),
                if compensator.is_sampled { "z" } else { "s" }
            ),
            Err(_) => "A controller".into(),
        },
    };
    format!("{kind}, for a step every {sample} s.\n * Plant: {plant}")
}

fn steps(design: &Design) -> Steps {
    Steps::of(
        &design.controller,
        design.limits,
        design.controller.sample_time,
    )
}

fn c_pid(design: &Design) -> (String, String, String) {
    let steps = steps(design);
    let fields = "    double integral;\n    double derivative;\n    double last_error;\n    double last_measured;\n    int has_measured;\n";
    let start = "    state->integral = 0.0;\n    state->derivative = 0.0;\n    state->last_error = 0.0;\n    state->last_measured = 0.0;\n    state->has_measured = 0;\n";
    let change = if steps.is_on_measurement {
        "(state->has_measured ? state->last_measured : measured) - measured"
    } else {
        "error - state->last_error"
    };
    let body = format!(
        "void NAME_start(NAME_state *state) {{\nSTART}}\n\n\
         double NAME_step(NAME_state *state, double wanted, double measured) {{\n    \
         const double error = wanted - measured;\n    \
         const double change = {change};\n    \
         state->derivative = {} * state->derivative + {} * change;\n    \
         const double growth = {} * error + {} * state->last_error;\n    \
         const double others = {} * error + state->derivative;\n    \
         const double ideal = others + state->integral + growth;\n    \
         const double output = limited(ideal);\n    \
         /* The integral waits while the output is at a limit. */\n    \
         if (!((ideal > output && growth > 0.0) || (ideal < output && growth < 0.0))) {{\n        \
         state->integral += growth;\n    }}\n    \
         state->last_error = error;\n    state->last_measured = measured;\n    \
         state->has_measured = 1;\n    return limited(others + state->integral);\n}}\n",
        exact(steps.derivative[0]),
        exact(steps.derivative[1]),
        exact(steps.integral[0]),
        exact(steps.integral[1]),
        exact(steps.proportional),
    );
    (fields.into(), start.into(), body)
}

fn model(design: &Design) -> Result<Model> {
    Model::new(
        &design.transfer(),
        &design.controller,
        design.limits,
        design.assumed_noise(),
    )
}

fn c_mpc(design: &Design) -> Result<(String, String, String)> {
    let model = model(design)?;
    let (states, moves) = (model.b.len(), model.curvature.rows);
    let fields =
        format!("    double states[{states}];\n    double moves[{moves}];\n    double last;\n");
    let start = format!(
        "    for (int i = 0; i < {states}; i++) state->states[i] = 0.0;\n    \
         for (int i = 0; i < {moves}; i++) state->moves[i] = 0.0;\n    state->last = 0.0;\n"
    );
    let braces = ['{', '}'];
    let mut body = format!("enum {{ STATES = {states}, MOVES = {moves}, ROUNDS = {ROUNDS} }};\n\n");
    let mut constant = |about: &str, name: &str, value: String| {
        write!(
            body,
            "/* {about} */\nstatic const double {name} = {value};\n\n"
        )
        .map_err(|error| error.to_string())
    };
    constant(
        "The plant, from one step to the next.",
        "A[STATES][STATES]",
        table(&model.a, braces),
    )?;
    constant(
        "What the output adds to the states.",
        "B[STATES]",
        list(&model.b, braces),
    )?;
    constant(
        "What the sensor sees of the states.",
        "C[STATES]",
        list(&model.c, braces),
    )?;
    constant(
        "How the states follow the sensor.",
        "L[STATES]",
        list(&model.correction, braces),
    )?;
    constant(
        "The cost of the moves.",
        "H[MOVES][MOVES]",
        table(&model.curvature, braces),
    )?;
    constant(
        "What the states change about it.",
        "F[MOVES][STATES]",
        table(&model.for_states, braces),
    )?;
    constant(
        "What the wanted value changes.",
        "G[MOVES]",
        list(&model.for_reference, braces),
    )?;
    write!(
        body,
        "void NAME_start(NAME_state *state) {{\nSTART}}\n\n\
         double NAME_step(NAME_state *state, double wanted, double measured) {{\n    \
         double missed = measured;\n    \
         for (int i = 0; i < STATES; i++) missed -= C[i] * state->states[i];\n    \
         for (int i = 0; i < STATES; i++) state->states[i] += L[i] * missed;\n\n    \
         double slope[MOVES];\n    \
         for (int i = 0; i < MOVES; i++) {{\n        \
         slope[i] = 0.0;\n        \
         for (int j = 0; j < STATES; j++) slope[i] += F[i][j] * state->states[j];\n        \
         slope[i] += G[i] * wanted;\n    }}\n    \
         slope[0] += {} * state->last;\n\n    \
         /* The moves of the last step are a good start, one step later. */\n    \
         for (int i = 0; i + 1 < MOVES; i++) state->moves[i] = state->moves[i + 1];\n    \
         for (int round = 0; round < ROUNDS; round++) {{\n        \
         for (int i = 0; i < MOVES; i++) {{\n            \
         double steepness = slope[i];\n            \
         for (int j = 0; j < MOVES; j++) steepness += H[i][j] * state->moves[j];\n            \
         state->moves[i] = limited(state->moves[i] - steepness / H[i][i]);\n        }}\n    }}\n\n    \
         const double output = state->moves[0];\n    \
         double next[STATES];\n    \
         for (int i = 0; i < STATES; i++) {{\n        \
         next[i] = B[i] * output;\n        \
         for (int j = 0; j < STATES; j++) next[i] += A[i][j] * state->states[j];\n    }}\n    \
         for (int i = 0; i < STATES; i++) state->states[i] = next[i];\n    \
         state->last = output;\n    return output;\n}}\n",
        exact(model.for_last)
    )
    .map_err(|error| error.to_string())?;
    Ok((fields, start, body))
}

pub fn python(design: &Design, request: &ExportRequest) -> Result<Exported> {
    let Prepared {
        design,
        options,
        notes,
    } = prepare(design, request)?;
    let name = identifier(&request.name);
    let about = about(&design).replace("\n * ", "\n");
    let lowest = limit(design.limits.lowest, "-math.inf");
    let highest = limit(design.limits.highest, "math.inf");
    let sample = exact(design.controller.sample_time);
    let class = match design.controller.kind {
        Kind::Pid => python_pid(&design),
        Kind::Mpc => python_mpc(&design)?,
        Kind::Compensator => python_sections(&design)?,
    };
    let text = format!(
        "\"\"\"{about}\nMade by Zee.\n\"\"\"\n\nimport math\n\n# The time between two steps, in seconds.\n\
         SAMPLE_TIME = {sample}\nLOWEST, HIGHEST = {lowest}, {highest}\n\n\n\
         def limited(value):\n    return min(max(value, LOWEST), HIGHEST)\n\n\n{class}"
    );
    Ok(Exported {
        files: vec![ExportedFile {
            name: format!("{name}.py"),
            text,
        }],
        notes,
        options,
    })
}

/// Each part as b0, b1, b2, a1, a2.
fn section_rows(design: &Design) -> Result<(Vec<Vec<f64>>, f64)> {
    let compensator = design.compensator()?;
    let sections = compensator.sections(design.controller.sample_time);
    let rows = sections.iter().map(|Section { b, a }| [&b[..], a].concat());
    Ok((rows.collect(), compensator.gain.signum()))
}

fn c_sections(design: &Design) -> Result<(String, String, String)> {
    let (rows, sign) = section_rows(design)?;
    let count = rows.len();
    let table: Vec<_> = rows
        .iter()
        .map(|row| format!("    {}", list(row, ['{', '}'])))
        .collect();
    let fields = format!("    double memory[{count}][2];\n");
    let start = format!(
        "    for (int i = 0; i < {count}; i++) state->memory[i][0] = state->memory[i][1] = 0.0;\n"
    );
    let body = format!(
        "enum {{ PARTS = {count} }};\n\n\
         /* Each part has at most two poles: b0, b1, b2, a1, a2. */\n\
         static const double PART[PARTS][5] = {{\n{},\n}};\n\n\
         void NAME_start(NAME_state *state) {{\nSTART}}\n\n\
         double NAME_step(NAME_state *state, double wanted, double measured) {{\n    \
         const double error = wanted - measured;\n    \
         double next[PARTS][2];\n    double value = error;\n    \
         for (int i = 0; i < PARTS; i++) {{\n        \
         const double *part = PART[i];\n        \
         const double result = part[0] * value + state->memory[i][0];\n        \
         next[i][0] = part[1] * value - part[3] * result + state->memory[i][1];\n        \
         next[i][1] = part[2] * value - part[4] * result;\n        \
         value = result;\n    }}\n    \
         const double output = limited(value);\n    \
         const double push = {} * error;\n    \
         /* The memory waits while the output is at a limit. */\n    \
         if (!((value > output && push > 0.0) || (value < output && push < 0.0))) {{\n        \
         for (int i = 0; i < PARTS; i++) {{\n            \
         state->memory[i][0] = next[i][0];\n            \
         state->memory[i][1] = next[i][1];\n        }}\n    }}\n    \
         return output;\n}}\n",
        table.join(",\n"),
        exact(sign),
    );
    Ok((fields, start, body))
}

fn python_sections(design: &Design) -> Result<String> {
    let (rows, sign) = section_rows(design)?;
    let table: Vec<_> = rows
        .iter()
        .map(|row| format!("    {}", list(row, ['[', ']'])))
        .collect();
    Ok(format!(
        "# Each part has at most two poles: b0, b1, b2, a1, a2.\nPARTS = [\n{},\n]\n\n\n\
         class Controller:\n    def __init__(self):\n        \
         self.memory = [(0.0, 0.0)] * len(PARTS)\n\n    \
         def step(self, wanted, measured):\n        \
         \"\"\"Call this once in each sample time. Returns the output for the plant.\"\"\"\n        \
         error = wanted - measured\n        value = error\n        following = []\n        \
         for (b0, b1, b2, a1, a2), (first, second) in zip(PARTS, self.memory):\n            \
         result = b0 * value + first\n            \
         following.append((b1 * value - a1 * result + second, b2 * value - a2 * result))\n            \
         value = result\n        \
         output = limited(value)\n        push = {} * error\n        \
         # The memory waits while the output is at a limit.\n        \
         if not ((value > output and push > 0) or (value < output and push < 0)):\n            \
         self.memory = following\n        \
         return output\n",
        table.join(",\n"),
        exact(sign),
    ))
}

fn python_pid(design: &Design) -> String {
    let steps = steps(design);
    let change = if steps.is_on_measurement {
        "(measured if self.last_measured is None else self.last_measured) - measured"
    } else {
        "error - self.last_error"
    };
    format!(
        "class Controller:\n    def __init__(self):\n        \
         self.integral = 0.0\n        self.derivative = 0.0\n        \
         self.last_error = 0.0\n        self.last_measured = None\n\n    \
         def step(self, wanted, measured):\n        \
         \"\"\"Call this once in each sample time. Returns the output for the plant.\"\"\"\n        \
         error = wanted - measured\n        change = {change}\n        \
         self.derivative = {} * self.derivative + {} * change\n        \
         growth = {} * error + {} * self.last_error\n        \
         others = {} * error + self.derivative\n        \
         ideal = others + self.integral + growth\n        \
         output = limited(ideal)\n        \
         # The integral waits while the output is at a limit.\n        \
         if not ((ideal > output and growth > 0) or (ideal < output and growth < 0)):\n            \
         self.integral += growth\n        \
         self.last_error = error\n        self.last_measured = measured\n        \
         return limited(others + self.integral)\n",
        exact(steps.derivative[0]),
        exact(steps.derivative[1]),
        exact(steps.integral[0]),
        exact(steps.integral[1]),
        exact(steps.proportional),
    )
}

fn python_mpc(design: &Design) -> Result<String> {
    let model = model(design)?;
    let brackets = ['[', ']'];
    Ok(format!(
        "# The plant, from one step to the next.\nA = {}\nB = {}\nC = {}\n\
         # How the states follow the sensor.\nL = {}\n\
         # The cost of the moves, and what changes it.\nH = {}\nF = {}\nG = {}\n\
         LAST = {}\nROUNDS = {ROUNDS}\n\n\n\
         def dot(one, other):\n    return sum(a * b for a, b in zip(one, other))\n\n\n\
         class Controller:\n    def __init__(self):\n        \
         self.states = [0.0] * len(B)\n        self.moves = [0.0] * len(G)\n        self.last = 0.0\n\n    \
         def step(self, wanted, measured):\n        \
         \"\"\"Call this once in each sample time. Returns the output for the plant.\"\"\"\n        \
         missed = measured - dot(C, self.states)\n        \
         self.states = [state + gain * missed for state, gain in zip(self.states, L)]\n        \
         slope = [dot(row, self.states) + factor * wanted for row, factor in zip(F, G)]\n        \
         slope[0] += LAST * self.last\n        \
         # The moves of the last step are a good start, one step later.\n        \
         self.moves = self.moves[1:] + self.moves[-1:]\n        \
         for _ in range(ROUNDS):\n            for i, row in enumerate(H):\n                \
         steepness = dot(row, self.moves) + slope[i]\n                \
         self.moves[i] = limited(self.moves[i] - steepness / row[i])\n        \
         output = self.moves[0]\n        \
         self.states = [dot(row, self.states) + b * output for row, b in zip(A, B)]\n        \
         self.last = output\n        return output\n",
        table(&model.a, brackets),
        list(&model.b, brackets),
        list(&model.c, brackets),
        list(&model.correction, brackets),
        table(&model.curvature, brackets),
        table(&model.for_states, brackets),
        list(&model.for_reference, brackets),
        exact(model.for_last),
    ))
}
