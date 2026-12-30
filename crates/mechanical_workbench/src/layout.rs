//! Which of the engine's commands have a button, in which group, and what a
//! person picks or types first. The engine describes the rest: the kinds of the
//! values, further options, and whether a command can run now.
//! `spec/docs/solidcraft-coverage.md` lists what is still missing.

use ui::IconName;

use crate::{
    drawing::{Shape, Step},
    freeform::OPENERS,
    standards::{HOLE_CLASSES, SCREWS, Standards, THREAD_CLASSES, THREADS},
};

#[derive(Clone, Copy, Debug)]
pub struct Operation {
    pub command: &'static str,
    pub title: &'static str,
    /// Operations with an icon also have a button of their own.
    pub icon: Option<IconName>,
    pub kind: Kind,
    /// Runs as soon as nothing is missing, without a confirmation.
    pub is_instant: bool,
    /// How to use it, where the names of the fields do not say enough.
    pub hint: Option<&'static str>,
    /// What the form asks instead while a person wants sizes of a standard.
    pub standard: Option<(fn(&Standards) -> bool, &'static [Field])>,
}

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Form(&'static [Field]),
    /// Drawn in the open sketch with clicks.
    Draw(Shape, &'static [Step]),
    /// Reads from the design and shows what it found.
    Report,
    /// The same, for a report that needs some values first.
    Check(&'static [Field]),
    /// Starts a study in the panel.
    MotionStudy,
    /// Shows all materials in a tab of their own.
    MaterialLibrary,
}

#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub label: &'static str,
    pub input: Input,
    pub first: Option<&'static str>,
    pub is_required: bool,
    /// Where the arrow on the canvas points that sets this size.
    pub along: Option<Along>,
    /// Another field, and the choices there for which this one counts.
    pub only: Option<(&'static str, &'static [&'static str])>,
    /// Another field that has to hold something before this one counts.
    pub beside: Option<&'static str>,
    /// What it means to leave it open.
    pub otherwise: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Along {
    /// Away from the plane of the chosen sketch.
    Sketch,
    /// Out of the picked face.
    Outward,
    /// Into the picked face.
    Inward,
    /// Away from the chosen plane.
    Plane,
    /// From the picked edge to where it will be rounded or cut.
    Edge,
}

impl Along {
    /// Whether the engine refuses a size that goes the other way.
    pub fn is_positive(self) -> bool {
        matches!(self, Along::Inward | Along::Edge)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    /// Typed or chosen, as the engine describes it.
    Value,
    Choice(&'static [&'static str]),
    /// Which of the other fields count. The engine does not hear of it.
    Mode(&'static [&'static str]),
    /// Three lengths with commas between them.
    Vector,
    /// An angle, for commands that would take a bare number as radians.
    Degrees,
    Pick(Target),
    PickMany(Target),
    /// As many as given here.
    PickSome(Target, usize),
    /// Curves of one sketch: the names of the parameters for both.
    Chain(&'static str, &'static str),
    Name(Source),
    Names(Source),
    /// Sketches in the order in which a solid passes through them.
    Sections,
    Plane,
    Axis,
    Direction,
    File(&'static [&'static str]),
    /// Many places in the sketch, from a table with two columns.
    Points,
    /// A size, and a length, of the chosen family of standard parts.
    PartSize,
    PartLength,
    /// A standard profile for the members of a frame.
    Profile,
}

/// What a click on the canvas picks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    Face,
    Edge,
    Vertex,
    Body,
    /// Any of a face, an edge, and a corner, with its kind.
    Geometry,
    /// Where a joint sits on a component.
    Place,
    /// A place on a component, as parameters of the command itself. The name
    /// of the one for the point starts with this.
    PlaceOf(&'static str),
    Curve,
    /// A curve, and the place where it was clicked as `at`.
    CurveAt,
    /// A curve, and the place where it was clicked as `near`.
    CurveNear,
    /// Any place in the open sketch.
    Spot,
    /// A face or an edge that goes through the sketch.
    Crossing,
    /// A point of a 3D scan.
    Scanned,
    SketchPoint,
    /// A curve or a point.
    SketchEntity,
    /// An area that the curves of a sketch enclose.
    Region,
    /// A hole or a flat face that holds a standard part.
    Seat,
    /// A face with the name of its body.
    FaceOfBody,
    /// The same, with its number on the body.
    NumberedFace,
    /// A curve and its sketch, for a command that takes one curve only.
    CurveOfSketch,
    /// A curve of a sketch that is not the open one.
    OtherCurve,
    /// A face, or a curve of another sketch, that meets another surface.
    Meeting,
    /// Edges of one body, with its name.
    EdgesOfBody,
    /// A face, for a point just inside of it.
    Inside,
    /// An exact place on a face.
    PlaceOnFace,
}

/// Lists of names to choose from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Sketches,
    Steps,
    Occurrences,
    Joints,
    Components,
    /// Components that come from another file.
    Links,
    /// Exploded views.
    Views,
    Pictures,
    Scans,
    Slicers,
    Materials,
    PlasticRules,
    /// The sizes of all steps.
    Sizes,
    /// Families of standard parts, such as hexagon nuts.
    StandardParts,
}

pub struct Menu {
    pub title: &'static str,
    pub operations: &'static [Operation],
}

pub struct Group {
    pub title: &'static str,
    pub menus: &'static [Menu],
}

const fn form(command: &'static str, title: &'static str, fields: &'static [Field]) -> Operation {
    Operation {
        command,
        title,
        icon: None,
        kind: Kind::Form(fields),
        is_instant: false,
        hint: None,
        standard: None,
    }
}

const fn instant(
    command: &'static str,
    title: &'static str,
    fields: &'static [Field],
) -> Operation {
    let mut operation = form(command, title, fields);
    operation.is_instant = true;
    operation
}

const fn draw(
    command: &'static str,
    title: &'static str,
    shape: Shape,
    steps: &'static [Step],
) -> Operation {
    let mut operation = form(command, title, &[]);
    operation.kind = Kind::Draw(shape, steps);
    operation
}

const fn report(command: &'static str, title: &'static str) -> Operation {
    let mut operation = form(command, title, &[]);
    operation.kind = Kind::Report;
    operation
}

const fn check(command: &'static str, title: &'static str, fields: &'static [Field]) -> Operation {
    let mut operation = form(command, title, &[]);
    operation.kind = Kind::Check(fields);
    operation
}

const fn motion_study(command: &'static str, title: &'static str) -> Operation {
    let mut operation = form(command, title, &[]);
    operation.kind = Kind::MotionStudy;
    operation
}

impl Operation {
    const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    const fn hint(mut self, hint: &'static str) -> Self {
        self.hint = Some(hint);
        self
    }

    const fn standard(
        mut self,
        is_wanted: fn(&Standards) -> bool,
        fields: &'static [Field],
    ) -> Self {
        self.standard = Some((is_wanted, fields));
        self
    }

    /// What the form asks a person who wants these standards.
    pub fn fields_for(&self, standards: &Standards) -> &'static [Field] {
        match self.standard {
            Some((is_wanted, fields)) if is_wanted(standards) => fields,
            _ => self.fields(),
        }
    }

    /// For a second place, where the tool is only in the list.
    const fn without_icon(mut self) -> Self {
        self.icon = None;
        self
    }

    fn fields(&self) -> &'static [Field] {
        match self.kind {
            Kind::Form(fields) | Kind::Check(fields) => fields,
            _ => &[],
        }
    }

    pub fn takes(&self, wanted: Input) -> bool {
        self.fields().iter().any(|field| field.input == wanted)
    }

    /// Whether the command does not change the design itself. Such a change shows
    /// no new part, and going back does not take it away.
    pub fn is_beside_design(&self) -> bool {
        self.command.starts_with("markup.")
            || self.command == SEND_TO_SLICER
            || OPENERS.contains(&self.command)
    }

    /// Whether the command belongs to the open sketch.
    pub fn is_for_sketch(&self) -> bool {
        self.command.starts_with("sketch.")
    }
}

const fn field(name: &'static str, label: &'static str, input: Input) -> Field {
    Field {
        name,
        label,
        input,
        first: None,
        is_required: true,
        along: None,
        only: None,
        beside: None,
        otherwise: "Automatic",
    }
}

/// A value that starts with something that works.
const fn value(name: &'static str, label: &'static str, first: &'static str) -> Field {
    let mut field = field(name, label, Input::Value);
    field.first = Some(first);
    field
}

impl Field {
    const fn optional(mut self) -> Self {
        self.is_required = false;
        self
    }

    const fn along(mut self, along: Along) -> Self {
        self.along = Some(along);
        self
    }

    const fn only(mut self, field: &'static str, choices: &'static [&'static str]) -> Self {
        self.only = Some((field, choices));
        self
    }

    const fn beside(mut self, field: &'static str) -> Self {
        self.beside = Some(field);
        self
    }

    const fn otherwise(mut self, meaning: &'static str) -> Self {
        self.otherwise = meaning;
        self
    }

    const fn first(mut self, first: &'static str) -> Self {
        self.first = Some(first);
        self
    }
}

const fn pick(name: &'static str, label: &'static str, target: Target) -> Field {
    field(name, label, Input::Pick(target))
}

const fn pick_many(name: &'static str, label: &'static str, target: Target) -> Field {
    field(name, label, Input::PickMany(target))
}

const fn option(name: &'static str, label: &'static str) -> Field {
    field(name, label, Input::Value).optional()
}

const BODIES: Field = pick_many("bodies", "Bodies", Target::Body);
const BODY: Field = pick("body", "Body", Target::Body);
const FACES: Field = pick_many("faces", "Faces", Target::Face);
const FACE: Field = pick("face", "Face", Target::Face);
const EDGES: Field = pick_many("edges", "Edges", Target::Edge);
/// Without a choice, the engine takes the last sketch.
const PROFILE: Field = field("sketch", "Sketch", Input::Name(Source::Sketches)).optional();
const REGIONS: Field = pick_many("profiles", "Areas", Target::Region).optional();
const PATH: Field = field("path", "Path", Input::Chain("path_sketch", "path"));
const CURVES: Field = field("curves", "Curves", Input::Chain("sketch", "curves"));
const OPERATION: Field = field(
    "operation",
    "Result",
    Input::Choice(&["new", "join", "cut", "intersect", "new_component"]),
)
.first("new");

/// What a choice of the result does, for those who do not know the word.
pub fn meaning(choice: &str) -> Option<&'static str> {
    Some(match choice {
        "new" => "Stays a body of its own, even where it touches another.",
        "join" => "Becomes one body with what it touches.",
        "cut" => "Is taken away from the bodies it goes through.",
        "intersect" => "Keeps only what it shares with a body.",
        "new_component" => "Becomes a part of its own, which joints can move.",
        "clearance" => "A screw of this size passes through (ISO 273).",
        "tapped" => "A screw of this size turns into it. Drilled as in ISO 2306.",
        "plain" => "Has any diameter that you type.",
        _ => return None,
    })
}
const AXIS: Field = field("axis", "Axis", Input::Axis);
const PLANE: Field = field("plane", "Plane", Input::Plane);
const SECTIONS: Field = field("sections", "Sketches", Input::Sections);
const POSITION: Field = pick("position", "Position", Target::PlaceOnFace);
const FIRST_EDGE: Field = pick("references.0.edge", "From Edge", Target::Edge)
    .optional()
    .otherwise("None");
const FIRST_DISTANCE: Field =
    value("references.0.distance", "Distance", "10").beside("references.0.edge");
const SECOND_EDGE: Field = pick("references.1.edge", "From Second Edge", Target::Edge)
    .optional()
    .otherwise("None")
    .beside("references.0.edge");
const SECOND_DISTANCE: Field =
    value("references.1.distance", "Second Distance", "10").beside("references.1.edge");
const HOLE_DEPTH: Field = value("depth", "Depth", "10")
    .along(Along::Inward)
    .optional()
    .otherwise("Through All");
const FIRST: Field = pick("a", "First", Target::Geometry);
const SECOND: Field = pick("b", "Second", Target::Geometry);
const THIRD: Field = pick("c", "Third", Target::Geometry);

/// The engine finds out which way of making it fits what was picked.
const REFERENCES: Field = pick_many("refs", "Faces, Edges, and Corners", Target::Geometry);

const THROUGH: Field = pick("at", "Through", Target::Spot);
/// Which of several solutions is meant.
const NEAR: Field = pick("near", "Place of the Circle", Target::Spot);

pub const EXTRUDE: &str = "solid.extrude";
pub const RECTANGLE: &str = "sketch.rectangle.two_point";
pub const DIMENSION: &str = "sketch.dimension";
pub const SURFACE_TYPES: &str = "inspect.surface_types";
pub const ACCESSIBILITY: &str = "inspect.accessibility";
pub const CONTROL_NET: &str = "inspect.control_net";

const CREATE: Menu = Menu {
    title: "Create",
    operations: &[
        form(
            EXTRUDE,
            "Extrude",
            &[
                value("distance", "Distance", "10").along(Along::Sketch),
                PROFILE,
                REGIONS,
                OPERATION,
            ],
        )
        .icon(IconName::Extrude),
        form(
            "solid.revolve",
            "Revolve",
            &[
                AXIS,
                value("angle", "Angle", "360"),
                PROFILE,
                REGIONS,
                OPERATION,
            ],
        )
        .icon(IconName::Revolve),
        form("solid.sweep", "Sweep", &[PATH, PROFILE, OPERATION]).icon(IconName::Sweep),
        form("solid.loft", "Loft", &[SECTIONS, OPERATION]).icon(IconName::Loft),
        form(
            "solid.hole",
            "Hole",
            &[
                POSITION,
                FIRST_EDGE,
                FIRST_DISTANCE,
                SECOND_EDGE,
                SECOND_DISTANCE,
                value("diameter", "Diameter", "5"),
                HOLE_DEPTH,
            ],
        )
        .standard(
            |standards| standards.iso_holes,
            &[
                POSITION,
                FIRST_EDGE,
                FIRST_DISTANCE,
                SECOND_EDGE,
                SECOND_DISTANCE,
                field(
                    "hole",
                    "Hole For",
                    Input::Mode(&["clearance", "tapped", "plain"]),
                )
                .first("clearance"),
                field("clearance", "Screw", Input::Choice(SCREWS))
                    .first("M6")
                    .only("hole", &["clearance"]),
                field("fit", "Fit", Input::Choice(&["close", "normal", "loose"]))
                    .first("normal")
                    .only("hole", &["clearance"]),
                field(
                    "head",
                    "Sunk Head",
                    Input::Choice(&["ISO 4762", "ISO 7380-1", "ISO 10642"]),
                )
                .optional()
                .otherwise("None")
                .only("hole", &["clearance"]),
                field("thread", "Thread", Input::Choice(THREADS))
                    .first("M6")
                    .only("hole", &["tapped"]),
                field("thread_class", "Tolerance", Input::Choice(HOLE_CLASSES))
                    .first("6H")
                    .only("hole", &["tapped"]),
                option("thread_depth", "Thread Depth")
                    .otherwise("Full Depth")
                    .only("hole", &["tapped"]),
                option("modeled", "Modeled").only("hole", &["tapped"]),
                value("diameter", "Diameter", "5").only("hole", &["plain"]),
                HOLE_DEPTH,
            ],
        )
        .hint(
            "Click where it goes. For exact distances, click From Edge, then an edge, and type. \
             Clear the depth to go all the way through.",
        )
        .icon(IconName::Hole),
        form(
            "solid.thread",
            "Thread",
            &[
                FACE,
                option("designation", "Size"),
                option("modeled", "Modeled"),
            ],
        )
        .standard(
            |standards| standards.iso_threads,
            &[
                FACE,
                field("designation", "Size", Input::Choice(THREADS))
                    .optional()
                    .otherwise("As the Face"),
                field("class", "Tolerance", Input::Choice(THREAD_CLASSES))
                    .optional()
                    .otherwise("6g or 6H")
                    .beside("designation"),
                option("modeled", "Modeled"),
            ],
        ),
        form(
            "solid.rib",
            "Rib",
            &[
                CURVES,
                value("thickness", "Thickness", "2"),
                value("depth", "Depth", "5"),
            ],
        ),
        form(
            "solid.web",
            "Web",
            &[
                CURVES,
                value("thickness", "Thickness", "2"),
                value("depth", "Depth", "5"),
            ],
        ),
        form(
            "solid.emboss",
            "Emboss",
            &[
                pick("face", "Face", Target::Face).optional(),
                value("depth", "Depth", "1"),
                PROFILE,
                option("mode", "Mode"),
            ],
        ),
        form(
            "solid.pipe",
            "Pipe",
            &[PATH, value("diameter", "Diameter", "5")],
        ),
        form(
            "solid.dome",
            "Dome",
            &[
                FACE,
                value("height", "Height", "3"),
                option("shape", "Shape"),
            ],
        ),
        form(
            "solid.coil",
            "Coil",
            &[
                value("diameter", "Diameter", "20"),
                value("height", "Height", "30"),
                value("pitch", "Pitch", "6"),
                value("section_size", "Section Size", "3"),
                OPERATION,
            ],
        ),
        form(
            "solid.box",
            "Box",
            &[
                value("length", "Length", "20"),
                value("width", "Width", "20"),
                value("height", "Height", "20"),
                OPERATION,
            ],
        ),
        form(
            "solid.cylinder",
            "Cylinder",
            &[
                value("diameter", "Diameter", "20"),
                value("height", "Height", "20"),
                OPERATION,
            ],
        ),
        form(
            "solid.sphere",
            "Sphere",
            &[value("diameter", "Diameter", "20"), OPERATION],
        ),
        form(
            "solid.cone",
            "Cone",
            &[
                value("diameter", "Diameter", "20"),
                option("top_diameter", "Top Diameter"),
                value("height", "Height", "20"),
                OPERATION,
            ],
        ),
        form(
            "solid.torus",
            "Torus",
            &[
                value("major", "Ring Radius", "20"),
                value("minor", "Tube Radius", "4"),
                OPERATION,
            ],
        ),
        form(
            "solid.wedge",
            "Wedge",
            &[
                value("length", "Length", "20"),
                value("width", "Width", "20"),
                value("height", "Height", "10"),
                value("top_x_min", "Top Starts at X", "0"),
                value("top_x_max", "Top Ends at X", "10"),
                value("top_z_min", "Top Starts at Z", "0"),
                value("top_z_max", "Top Ends at Z", "20"),
                OPERATION,
            ],
        ),
        form("solid.bounding_solid", "Bounding Solid", &[BODIES]),
        form(
            "solid.boundary_fill",
            "Fill between Bodies",
            &[
                pick_many("tools", "Bodies Around It", Target::Body),
                pick_many("cells", "Faces of What to Fill", Target::Inside),
                field(
                    "operation",
                    "Result",
                    Input::Choice(&["new", "join", "cut", "intersect", "new_component"]),
                )
                .first("new"),
                option("remove_tools", "Remove the Bodies"),
            ],
        ),
    ],
};

const MODIFY: Menu = Menu {
    title: "Modify",
    operations: &[
        form(
            "solid.press_pull",
            "Press Pull",
            &[
                FACE,
                value("distance", "Distance", "5").along(Along::Outward),
            ],
        )
        .icon(IconName::PressPull),
        form(
            "solid.fillet",
            "Fillet",
            &[EDGES, value("radius", "Radius", "2").along(Along::Edge)],
        )
        .icon(IconName::Fillet),
        form(
            "solid.chamfer",
            "Chamfer",
            &[EDGES, value("distance", "Distance", "2").along(Along::Edge)],
        )
        .icon(IconName::Chamfer),
        form(
            "solid.shell",
            "Shell",
            &[
                pick_many("faces", "Faces to Open", Target::Face),
                value("thickness", "Thickness", "2").along(Along::Inward),
            ],
        )
        .icon(IconName::Shell),
        form(
            "solid.draft",
            "Draft",
            &[
                FACES,
                value("angle", "Angle", "3"),
                field("neutral", "Neutral Plane", Input::Plane).first("XY"),
            ],
        ),
        form(
            "solid.combine",
            "Combine",
            &[
                pick("target", "Target", Target::Body),
                pick_many("tools", "Tools", Target::Body),
                field(
                    "operation",
                    "Operation",
                    Input::Choice(&["join", "cut", "intersect"]),
                )
                .first("join"),
                option("keep_tools", "Keep Tools"),
            ],
        ),
        form(
            "solid.move",
            "Move or Copy",
            &[
                BODIES,
                field("translate", "Distance X, Y, Z", Input::Vector).first("10, 0, 0"),
                option("angle", "Angle"),
                option("copy", "Copy"),
            ],
        )
        .icon(IconName::HandMove),
        form(
            "solid.scale",
            "Scale",
            &[BODIES, value("factor", "Factor", "1.5")],
        ),
        form(
            "solid.align",
            "Align Bodies",
            &[
                BODIES,
                pick("from_face", "Face to Move", Target::Face),
                pick("to_face", "Onto Face", Target::Face),
                option("flip", "Flip"),
                option("angle", "Angle"),
            ],
        ),
        form("solid.split_body", "Split Body", &[BODY, PLANE]),
        form("solid.split_face", "Split Face", &[FACES, PLANE]),
        form(
            "solid.offset_face",
            "Offset Face",
            &[
                FACES,
                value("distance", "Distance", "2").along(Along::Outward),
            ],
        ),
        form(
            "solid.transform_face",
            "Move Face",
            &[
                FACE,
                field("translate", "Distance X, Y, Z", Input::Vector).first("0, 0, 2"),
            ],
        ),
        form(
            "solid.replace_face",
            "Replace Face",
            &[FACES, field("target", "With Plane", Input::Plane)],
        ),
        form("face.delete", "Delete Face", &[FACES]),
        form(
            "solid.vertex_chamfer",
            "Chamfer Corner",
            &[
                pick_many("vertices", "Corners", Target::Vertex),
                value("distance", "Distance", "2"),
            ],
        ),
        form(
            "solid.dogbone",
            "Dogbone Corners",
            &[
                pick_many("edges", "Inside Corners", Target::Edge),
                value("diameter", "Tool Diameter", "3"),
                option("style", "Style"),
            ],
        ),
        form(
            "solid.finger_joint",
            "Finger Joint",
            &[
                field("bodies", "Two Bodies", Input::PickSome(Target::Body, 2)),
                option("count", "Fingers"),
                option("clearance", "Clearance"),
            ],
        ),
        form("solid.remove", "Remove Body", &[BODIES]),
        form(
            "body.rename",
            "Rename Body",
            &[BODY, field("name", "New Name", Input::Value)],
        ),
        ASSIGN_MATERIAL,
        MATERIAL_LIBRARY,
        form(
            "appearance.assign",
            "Appearance",
            &[BODIES, value("color", "Color", "#4a90d9")],
        ),
        form(
            "timeline.suppress",
            "Suppress Steps",
            &[
                field("features", "Steps", Input::Names(Source::Steps)),
                value("suppressed", "Suppress", "true"),
            ],
        ),
        form(
            "timeline.rename",
            "Rename Step",
            &[
                field("feature", "Step", Input::Name(Source::Steps)),
                field("name", "New Name", Input::Value),
            ],
        ),
        form(
            "timeline.delete",
            "Delete Steps",
            &[field("features", "Steps", Input::Names(Source::Steps))],
        ),
        instant("timeline.compute_all", "Calculate All Steps Again", &[]),
        form(
            "config.configure",
            "Make Variants",
            &[
                field("params", "Sizes That Differ", Input::Names(Source::Sizes)).optional(),
                field(
                    "features",
                    "Steps to Leave Out",
                    Input::Names(Source::Steps),
                )
                .optional(),
            ],
        ),
    ],
};

pub const MATERIAL: &str = "material.assign";
const ASSIGN_MATERIAL: Operation = form(
    MATERIAL,
    "Material",
    &[
        BODIES,
        field("material", "Material", Input::Name(Source::Materials)).first("Steel S235"),
    ],
);
const MATERIAL_LIBRARY: Operation = {
    let mut operation = form("material.create", "Material Library", &[]);
    operation.kind = Kind::MaterialLibrary;
    operation
};

const PATTERN: Menu = Menu {
    title: "Pattern",
    operations: &[
        form(
            "solid.pattern.rectangular",
            "Rectangular Pattern",
            &[
                BODIES.optional(),
                field("features", "Steps", Input::Names(Source::Steps)).optional(),
                field("dir1", "Direction", Input::Direction).first("X"),
                value("count1", "Count", "3"),
                value("spacing1", "Spacing", "20"),
                field("dir2", "Second Direction", Input::Direction).optional(),
                option("count2", "Second Count"),
                option("spacing2", "Second Spacing"),
            ],
        ),
        form(
            "solid.pattern.circular",
            "Circular Pattern",
            &[
                BODIES.optional(),
                field("features", "Steps", Input::Names(Source::Steps)).optional(),
                AXIS.first("Z"),
                value("count", "Count", "4"),
                option("angle", "Total Angle"),
            ],
        ),
        form(
            "solid.pattern.path",
            "Pattern on Path",
            &[
                BODIES.optional(),
                field("features", "Steps", Input::Names(Source::Steps)).optional(),
                PATH,
                value("count", "Count", "3"),
                value("spacing", "Spacing", "20"),
            ],
        ),
        form(
            "solid.mirror",
            "Mirror",
            &[
                BODIES.optional(),
                field("features", "Steps", Input::Names(Source::Steps)).optional(),
                PLANE,
            ],
        )
        .icon(IconName::MirrorHorizontal),
    ],
};

const CONSTRUCT: Menu = Menu {
    title: "Construct",
    operations: &[
        form(
            "construct.plane.offset",
            "Offset Plane",
            &[
                field("base", "From", Input::Plane).first("XY"),
                value("offset", "Distance", "20").along(Along::Plane),
            ],
        )
        .icon(IconName::ConstructionPlane),
        form("construct.plane", "Plane from What You Pick", &[REFERENCES]),
        form("construct.axis", "Axis from What You Pick", &[REFERENCES]),
        form("construct.point", "Point from What You Pick", &[REFERENCES]),
        form(
            "construct.plane.at_angle",
            "Plane at Angle",
            &[
                pick("axis", "Edge", Target::Geometry),
                value("angle", "Angle", "45"),
            ],
        ),
        form("construct.plane.midplane", "Midplane", &[FIRST, SECOND]),
        form(
            "construct.plane.two_edges",
            "Plane Through Two Edges",
            &[FIRST, SECOND],
        ),
        form(
            "construct.plane.three_points",
            "Plane Through Three Points",
            &[FIRST, SECOND, THIRD],
        ),
        form(
            "construct.plane.axis_point",
            "Plane Through Edge and Point",
            &[
                pick("axis", "Edge", Target::Geometry),
                pick("point", "Point", Target::Geometry),
            ],
        ),
        form(
            "construct.plane.perpendicular",
            "Plane Square to Face",
            &[
                pick("plane", "Face", Target::Geometry),
                pick("line", "Edge It Holds", Target::Geometry),
            ],
        ),
        form(
            "construct.plane.square_to_line",
            "Plane Square to Edge",
            &[
                pick("line", "Edge", Target::Geometry),
                pick("point", "Through", Target::Geometry),
            ],
        ),
        form(
            "construct.plane.tangent",
            "Tangent Plane",
            &[pick("face", "Round Face", Target::Geometry)],
        ),
        form(
            "construct.plane.along_path",
            "Plane Along Edge",
            &[
                pick("path", "Edge", Target::Geometry),
                value("t", "Position, 0 to 1", "0.5"),
            ],
        ),
        form(
            "construct.axis.edge",
            "Axis Through Edge",
            &[pick("edge", "Edge", Target::Geometry)],
        ),
        form(
            "construct.axis.through_cylinder",
            "Axis Through Cylinder",
            &[pick("face", "Round Face", Target::Geometry)],
        ),
        form(
            "construct.axis.two_points",
            "Axis Through Two Points",
            &[FIRST, SECOND],
        ),
        form(
            "construct.axis.two_planes",
            "Axis Through Two Planes",
            &[FIRST, SECOND],
        ),
        form(
            "construct.axis.normal_to_face",
            "Axis Square to Face",
            &[
                pick("face", "Face", Target::Geometry),
                pick("point", "Point", Target::Geometry),
            ],
        ),
        form(
            "construct.point.vertex",
            "Point at Corner",
            &[pick("point", "Corner", Target::Geometry)],
        ),
        form(
            "construct.point.two_edges",
            "Point Through Two Edges",
            &[FIRST, SECOND],
        ),
        form(
            "construct.point.three_planes",
            "Point Through Three Planes",
            &[FIRST, SECOND, THIRD],
        ),
        form(
            "construct.point.center",
            "Point at Center",
            &[pick("of", "Round Edge or Face", Target::Geometry)],
        ),
        form(
            "construct.point.edge_plane",
            "Point at Edge and Plane",
            &[
                pick("edge", "Edge", Target::Geometry),
                pick("plane", "Plane", Target::Geometry),
            ],
        ),
        form(
            "construct.point.along_path",
            "Point Along Edge",
            &[
                pick("path", "Edge", Target::Geometry),
                value("t", "Position, 0 to 1", "0.5"),
            ],
        ),
        form(
            "construct.point.average",
            "Point Between Points",
            &[pick_many("points", "Corners", Target::Geometry)],
        ),
    ],
};

const SOURCE_SKETCH: Field = field("sketch", "Sketch", Input::Name(Source::Sketches));

const FREEFORM: Menu = Menu {
    title: "Freeform",
    operations: &[
        form(
            "form.prototype.create",
            "Freeform Shape",
            &[
                field(
                    "primitive",
                    "Start From",
                    Input::Choice(&[
                        "box", "cylinder", "sphere", "quadball", "torus", "pipe", "tube", "face",
                    ]),
                )
                .first("box"),
                value("size", "Size", "40"),
            ],
        )
        .icon(IconName::Freeform),
        form(
            "form.pipe",
            "Freeform Pipe",
            &[SOURCE_SKETCH, value("diameter", "Diameter", "10")],
        ),
        form(
            "form.extrude",
            "Freeform Extrude",
            &[
                SOURCE_SKETCH,
                value("distance", "Distance", "20").along(Along::Sketch),
            ],
        ),
        form(
            "form.surface",
            "Freeform Surface on Face",
            &[pick("face", "Face", Target::NumberedFace)],
        ),
        form("form.edit_face", "Edit Face as Freeform", &[FACE]),
        form(
            "surface.tspline",
            "Control Point Surface",
            &[
                field("size", "Width and Length", Input::Vector).first("40, 40"),
                PLANE.optional(),
            ],
        ),
        form(
            "form.blend.import",
            "Blender Shapes",
            &[field("path", "File", Input::File(&["blend"]))],
        ),
    ],
};

const SURFACE_CREATE: Menu = Menu {
    title: "Create",
    operations: &[
        form(
            "surface.extrude",
            "Extrude Surface",
            &[
                CURVES,
                value("distance", "Distance", "10").along(Along::Sketch),
            ],
        )
        .icon(IconName::Extrude),
        form(
            "surface.revolve",
            "Revolve Surface",
            &[CURVES, AXIS, value("angle", "Angle", "360")],
        )
        .icon(IconName::Revolve),
        form("surface.sweep", "Sweep Surface", &[PATH, PROFILE]).icon(IconName::Sweep),
        form("surface.loft", "Loft Surface", &[SECTIONS]).icon(IconName::Loft),
        form(
            "surface.patch",
            "Patch",
            &[
                EDGES.optional(),
                PROFILE,
                option("continuity", "Continuity"),
            ],
        ),
        form(
            "surface.offset",
            "Offset Surface",
            &[FACES, value("distance", "Distance", "2")],
        ),
        form(
            "surface.ruled",
            "Ruled Surface",
            &[BODY, EDGES, value("distance", "Distance", "5")],
        ),
        form("surface.midsurface", "Midsurface", &[BODY]),
        form(
            "surface.boundary",
            "Boundary Surface",
            &[CURVES, option("continuity", "Smoothness")],
        ),
        form(
            "surface.thicken",
            "Thicken",
            &[BODIES, value("thickness", "Thickness", "2"), OPERATION],
        )
        .icon(IconName::Shell),
        form(
            "surface.blend",
            "Blend between Edges",
            &[
                pick_many("from", "From Edges", Target::EdgesOfBody),
                pick_many("to", "To Edges", Target::EdgesOfBody),
                option("stitch", "Join to Both"),
            ],
        ),
    ],
};

const SURFACE_MODIFY: Menu = Menu {
    title: "Modify",
    operations: &[
        form("surface.stitch", "Stitch", &[BODIES]),
        form("surface.unstitch", "Unstitch", &[BODY]),
        form(
            "surface.trim",
            "Trim",
            &[BODY, PLANE, pick("keep", "Side to Keep", Target::Face)],
        ),
        form(
            "surface.extend",
            "Extend",
            &[BODY, EDGES, value("distance", "Distance", "5")],
        ),
        form(
            "surface.fillet",
            "Fillet Between Surfaces",
            &[FIRST_FACE, SECOND_FACE, value("radius", "Radius", "2")],
        ),
        form(
            "surface.chamfer",
            "Chamfer Between Surfaces",
            &[FIRST_FACE, SECOND_FACE, value("distance", "Distance", "2")],
        ),
        form(
            "surface.untrim",
            "Untrim",
            &[
                pick("face", "Face", Target::FaceOfBody),
                field("outer", "Outer Edge Too", Input::Value).optional(),
            ],
        ),
        form("surface.reverse_normal", "Reverse Normal", &[BODY]),
        form("surface.fair", "Smooth", &[BODY]),
        form(
            "surface.match",
            "Match to Another Surface",
            &[
                pick("body", "Surface to Change", Target::Body),
                pick("target", "Surface It Meets", Target::Body),
                pick_many("edges", "Edges Where It Meets", Target::Edge),
                option("order", "Smoothness"),
            ],
        ),
        form(
            "surface.morph",
            "Morph",
            &[
                BODY,
                pick("base", "From the Shape Of", Target::Body),
                pick("control", "To the Shape Of", Target::Body),
                option("keep_original", "Keep the Original"),
            ],
        ),
    ],
};

const FIRST_FACE: Field = pick("a", "First Face", Target::FaceOfBody);
const SECOND_FACE: Field = pick("b", "Second Face", Target::FaceOfBody);
const FOLD_LINE: Field = pick("curve", "Sketched Line", Target::CurveOfSketch);

const SHEET: Menu = Menu {
    title: "Sheet Metal",
    operations: &[
        form("sheet.flange", "Sheet from Sketch", &[PROFILE]),
        form("sheet.tab", "Tab", &[PROFILE]),
        form("sheet.hem", "Hem", &[EDGES, value("length", "Length", "5")]),
        form("sheet.convert", "Convert to Sheet Metal", &[BODY]),
        form("sheet.recognize", "Recognize Sheet Metal", &[BODY]),
        form(
            "sheet.fold",
            "Fold Along Line",
            &[
                FOLD_LINE,
                value("angle", "Angle", "90"),
                option("flip", "Flip"),
            ],
        ),
        form(
            "sheet.jog",
            "Jog",
            &[
                FOLD_LINE,
                value("offset", "Offset", "15"),
                option("flip", "Flip"),
            ],
        ),
        form(
            "sheet.path_flange",
            "Flange Along Path",
            &[pick("edge", "Edge", Target::Edge), CURVES],
        ),
        form(
            "sheet.perforate",
            "Perforate",
            &[
                BODY,
                value("diameter", "Hole Diameter", "3"),
                value("pitch", "Distance Between Holes", "6"),
                field("cut", "Holes", Input::Choice(&["model", "annotate"])).first("model"),
            ],
        ),
        form(
            "sheet.hardware",
            "Press-In Hardware",
            &[
                POSITION,
                field(
                    "kind",
                    "Kind",
                    Input::Choice(&["nut", "flush_nut", "stud", "standoff"]),
                )
                .first("nut"),
                value("thread", "Thread", "M4"),
                option("length", "Length"),
            ],
        ),
        form(
            "sheet.manage_rules",
            "Sheet Metal Rule",
            &[
                value("name", "Name", "My Rule"),
                value("thickness", "Thickness", "2"),
                value("bend_radius", "Bend Radius", "2"),
                value("k_factor", "K Factor", "0.44"),
                option("gap", "Gap at Corners"),
            ],
        ),
        instant("sheet.unfold", "Unfold", &[]),
        instant("sheet.refold", "Refold", &[]),
        instant("sheet.flat_pattern", "Flat Pattern", &[]),
        form(
            "sheet.corner_join",
            "Join Corner",
            &[
                field(
                    "covering",
                    "Edge of the Covering Wall",
                    Input::PickSome(Target::EdgesOfBody, 1),
                ),
                field(
                    "covered",
                    "Edge of the Covered Wall",
                    Input::PickSome(Target::EdgesOfBody, 1),
                ),
                field(
                    "kind",
                    "Corner",
                    Input::Choice(&["butt", "partial_overlap", "full_overlap"]),
                )
                .first("full_overlap"),
                value("overlap", "Overlap", "1").only("kind", &["partial_overlap"]),
                value("gap", "Gap", "0.1"),
            ],
        )
        .hint(
            "Closes the corner between two bent walls. Click an edge of each wall. The walls never \
             touch, because the flat sheet has to be cut between them.",
        ),
    ],
};

const PLASTIC: Menu = Menu {
    title: "Plastic",
    operations: &[
        form(
            "plastic.boss",
            "Boss",
            &[
                POSITION,
                value("diameter", "Diameter", "6"),
                value("height", "Height", "8"),
            ],
        ),
        form(
            "plastic.lip",
            "Lip",
            &[
                pick("face", "Rim", Target::Face),
                value("height", "Height", "1"),
                value("width", "Width", "1"),
            ],
        ),
        form(
            "plastic.rest",
            "Rest",
            &[
                POSITION,
                value("width", "Width", "5"),
                value("height", "Height", "2"),
            ],
        ),
        form(
            "plastic.snap_fit",
            "Snap Fit",
            &[
                POSITION,
                field("hook", "Hook Points To", Input::Direction).first("X"),
                value("length", "Length", "12"),
                value("width", "Width", "6"),
                value("thickness", "Thickness", "2"),
                value("catch_depth", "Hook Depth", "1.5"),
                value("catch_length", "Hook Length", "3"),
            ],
        ),
        form(
            "solid.parting_draft",
            "Parting Draft",
            &[BODY, PLANE.first("XY"), value("angle", "Angle", "3")],
        ),
        form(
            "plastic.assign_rule",
            "Assign Rule",
            &[
                BODIES,
                field("rule", "Rule", Input::Name(Source::PlasticRules)),
            ],
        ),
        form(
            "plastic.manage_rules",
            "Change or Add Rule",
            &[
                field("name", "Name", Input::Value),
                field("from", "Starts From", Input::Name(Source::PlasticRules)).optional(),
                option("material", "Material"),
                option("thickness", "Wall Thickness"),
                option("draft", "Draft"),
                option("clearance", "Clearance"),
            ],
        ),
    ],
};

const FRAME_FACES: Field = pick_many("faces", "Ends of Members", Target::NumberedFace);

const FRAME: Menu = Menu {
    title: "Frame",
    operations: &[
        form(
            "frame.member",
            "Member Along Sketch",
            &[
                field("sketch", "Sketch", Input::Name(Source::Sketches)),
                field("profile", "Profile", Input::Profile).first("SHS 40x40x3.2"),
                option("corner", "Corners"),
                option("angle", "Turn"),
            ],
        ),
        form(
            "frame.trim",
            "Trim or Extend Members",
            &[
                pick("to", "Up to Member", Target::Body),
                pick_many("members", "Members to Change", Target::Body),
            ],
        ),
        form(
            "frame.rotate_member",
            "Turn Member",
            &[
                pick("face", "Face of the Member", Target::NumberedFace),
                value("angle", "Angle", "45"),
            ],
        ),
        form(
            "frame.end_plate",
            "End Plate",
            &[pick_many("faces", "Ends of Members", Target::NumberedFace)],
        ),
        form(
            "frame.end_cap",
            "End Cap",
            &[FRAME_FACES, value("thickness", "Thickness", "3")],
        ),
        form(
            "frame.gusset",
            "Gusset",
            &[
                field(
                    "supports",
                    "Two Faces That Meet",
                    Input::PickSome(Target::NumberedFace, 2),
                ),
                value("leg1", "First Leg", "50"),
                value("leg2", "Second Leg", "50"),
                value("thickness", "Thickness", "5"),
            ],
        )
        .hint(
            "A gusset is a triangular plate that stiffens a corner. Click the two faces that form \
             the inside of the corner. The legs are how far the plate reaches along each face.",
        ),
        form(
            "frame.plate",
            "Mounting Plate",
            &[
                FACE,
                value("width", "Width", "80"),
                value("height", "Height", "80"),
                value("thickness", "Thickness", "5"),
            ],
        ),
    ],
};

const WELD: Menu = Menu {
    title: "Weld",
    operations: &[form(
        "weld.create",
        "Weld",
        &[
            field(
                "weld_type",
                "Kind",
                Input::Choice(&[
                    "fillet",
                    "butt",
                    "spot",
                    "seam",
                    "stud",
                    "surfacing",
                    "plug",
                ]),
            )
            .first("fillet"),
            pick_many("picks.line", "Faces to Join", Target::NumberedFace)
                .only("weld_type", &["fillet", "seam"]),
            pick_many("picks.groove", "Faces to Join", Target::NumberedFace)
                .only("weld_type", &["butt"]),
            pick_many("picks.point", "Where It Goes", Target::NumberedFace)
                .only("weld_type", &["spot", "stud"]),
            pick_many("picks.area", "Faces to Cover", Target::NumberedFace)
                .only("weld_type", &["surfacing"]),
            pick_many("picks.hole", "Wall of the Hole", Target::NumberedFace)
                .only("weld_type", &["plug"]),
            value("size.a", "Throat", "3").only("weld_type", &["fillet"]),
            value("size.d", "Diameter", "5").only("weld_type", &["spot", "stud"]),
            value("size.w", "Width", "3").only("weld_type", &["seam"]),
            value("size.t", "Thickness", "2").only("weld_type", &["surfacing"]),
            value("size.h", "Depth", "3").only("weld_type", &["plug"]),
            option("side", "Side"),
        ],
    )],
};

const COMPONENTS: Menu = Menu {
    title: "Components",
    operations: &[
        INSERT_DESIGN,
        INSERT_BOARD,
        INSERT_CAD_FILE,
        STANDARD_PART,
        form(
            "component.create",
            "New Component",
            &[field("name", "Name", Input::Value).optional()],
        )
        .icon(IconName::Box),
        form("component.from_bodies", "Components from Bodies", &[BODIES]),
        form(
            "occurrence.copy",
            "Place Another Copy",
            &[
                OCCURRENCE,
                field("translate", "Distance X, Y, Z", Input::Vector).first("20, 0, 0"),
            ],
        ),
        form(
            "component.rename",
            "Rename Component",
            &[
                field("component", "Component", Input::Name(Source::Components)),
                field("name", "New Name", Input::Value),
            ],
        ),
        PART_DETAILS,
        instant("component.update_links", "Update Links", &[]),
        form(
            "component.break_link",
            "Break Link",
            &[field("component", "Component", Input::Name(Source::Links))],
        ),
    ],
};

const PART_DETAILS: Operation = form(
    "component.metadata.set",
    "Part Details",
    &[
        field("component", "Component", Input::Name(Source::Components)),
        option("part_number", "Part Number"),
        option("description", "Description"),
        option("finish", "Finish"),
        option("revision", "Revision"),
    ],
);

/// These run without a preview, because a board can take long to build.
const INSERT_DESIGN: Operation = instant(
    "component.insert_design",
    "Insert Design",
    &[field("path", "Design", Input::File(&["sc"]))],
)
.icon(IconName::Part);
const INSERT_BOARD: Operation = instant(
    "file.insert_gerber",
    "Insert Circuit Board",
    &[field("set", "KiCad Board", Input::File(&["kicad_pcb"]))],
)
.icon(IconName::Footprint);

const INSERT_CAD_FILE: Operation = instant(
    "file.insert_step",
    "Insert STEP or CAD File",
    &[field(
        "path",
        "File",
        Input::File(&["step", "stp", "iges", "igs", "3dm", "fcstd"]),
    )],
);

const OCCURRENCE: Field = field("occurrence", "Component", Input::Name(Source::Occurrences));

const PLACE: Menu = Menu {
    title: "Position",
    operations: &[
        form(
            "occurrence.move",
            "Move or Turn Component",
            &[
                OCCURRENCE,
                field("translate", "Distance X, Y, Z", Input::Vector).first("10, 0, 0"),
                field("axis", "Turn Around", Input::Direction).first("Z"),
                field("angle", "Angle", Input::Degrees).first("0"),
                field("space", "Directions of", Input::Choice(&["world", "local"])).first("world"),
            ],
        )
        .icon(IconName::HandMove),
        form(
            "occurrence.align",
            "Align Components",
            &[
                pick("occurrence", "Face to Move", Target::PlaceOf("from_")),
                pick("to_face", "Onto Face", Target::Face),
                option("flip", "Flip"),
                option("angle", "Angle"),
            ],
        ),
        form(
            "occurrence.ground",
            "Fix in Place or Release",
            &[OCCURRENCE],
        ),
        instant("component.capture_position", "Keep This Position", &[]),
        instant("component.revert_position", "Go Back to Kept Position", &[]),
    ],
};

const MOTION: Menu = Menu {
    title: "Motion",
    operations: &[
        motion_study("motion.study", "Motion Study").icon(IconName::PlayOutlined),
        form(
            "joint.motion_link",
            "Motion Link",
            &[JOINT_A, JOINT_B, value("ratio", "Ratio", "1")],
        ),
        form(
            "joint.gear",
            "Gear Pair",
            &[
                JOINT_A,
                JOINT_B,
                value("ra", "First Radius", "10"),
                value("rb", "Second Radius", "20"),
            ],
        ),
        form(
            "joint.rack_pinion",
            "Rack and Pinion",
            &[JOINT_A, JOINT_B, value("radius", "Radius", "10")],
        ),
        form(
            "joint.screw",
            "Screw",
            &[JOINT_A, JOINT_B, value("pitch", "Pitch", "2")],
        ),
        form(
            "contact.create",
            "Contact Set",
            &[OCCURRENCES, field("name", "Name", Input::Value).optional()],
        ),
        instant("contact.enable_sets", "Stop at Contact in Sets", &[]),
        instant("contact.enable_all", "Stop at Every Contact", &[]),
        instant("contact.disable_all", "Ignore Contact", &[]),
        form(
            "joint.cam",
            "Cam",
            &[
                field("a", "Joint of the Cam", Input::Name(Source::Joints)),
                field("b", "Joint of the Follower", Input::Name(Source::Joints)),
                pick_many("profile.edges", "Edges around the Cam", Target::Edge),
                field(
                    "follower",
                    "Follower",
                    Input::Choice(&["knife", "roller", "flat"]),
                )
                .first("knife"),
                value("radius", "Roller Radius", "5").only("follower", &["roller"]),
                pick("tip", "Touches At", Target::Place)
                    .optional()
                    .only("follower", &["knife", "roller"]),
                option("flip", "Other Side"),
            ],
        ),
    ],
};

const EXPLODE: Menu = Menu {
    title: "Exploded View",
    operations: &[
        form(
            "explode.create",
            "New Exploded View",
            &[
                field("name", "Name", Input::Value).optional(),
                value("scale", "Distance", "1"),
            ],
        ),
        form("explode.show", "Show Exploded View", &[VIEW]),
        form("explode.delete", "Delete Exploded View", &[VIEW]),
    ],
};

const VIEW: Field = field("view", "View", Input::Name(Source::Views));
const OCCURRENCES: Field = field(
    "occurrences",
    "Components",
    Input::Names(Source::Occurrences),
);
const JOINT: Field = field("joint", "Joint", Input::Name(Source::Joints));

const RELATIONS: &[&str] = &[
    "mate",
    "flush",
    "distance",
    "concentric",
    "insert",
    "parallel",
    "perpendicular",
    "angle",
    "tangent",
    "center",
];

const JOINTS_MENU: Menu = Menu {
    title: "Joints",
    operations: &[
        form(
            "joint.create",
            "Joint",
            &[
                field("type", "Motion", Input::Choice(JOINTS)).first("revolute"),
                pick("a", "Moving Part", Target::Place),
                pick("b", "Joins To", Target::Place),
                option("flip", "Flip"),
                option("offset", "Offset"),
                option("angle", "Angle"),
            ],
        )
        .icon(IconName::LinkageJoint),
        form(
            "joint.origin",
            "Joint Origin",
            &[
                pick("occurrence", "Place", Target::PlaceOf("")),
                option("name", "Name"),
            ],
        ),
        form(
            "joint.as_built",
            "Joint Where They Are",
            &[
                field("type", "Motion", Input::Choice(JOINTS)).first("rigid"),
                field("a", "Moving Part", Input::Name(Source::Occurrences)),
                field("b", "Joins To", Input::Name(Source::Occurrences)),
            ],
        ),
        form("joint.rigid_group", "Rigid Group", &[OCCURRENCES]),
        form(
            "assembly.constraint.create",
            "Constrain",
            &[
                field("type", "Relation", Input::Choice(RELATIONS)).first("mate"),
                pick("a", "Stays", Target::Place),
                pick("b", "Moves", Target::Place),
                option("offset", "Distance"),
                option("angle", "Angle"),
                option("flip", "Flip"),
            ],
        ),
        form(
            "joint.limits",
            "Joint Limits",
            &[JOINT, option("min", "Lowest"), option("max", "Highest")],
        ),
        form("joint.delete", "Delete Joint", &[JOINT]),
    ],
};

const JOINT_A: Field = field("a", "First Joint", Input::Name(Source::Joints));
const JOINT_B: Field = field("b", "Second Joint", Input::Name(Source::Joints));

const IMAGE_FILE: Field = field("path", "File", Input::File(&["png", "jpg", "jpeg", "svg"]));
const SCAN: Field = field("cloud", "Scan", Input::Name(Source::Scans));

const INSERT: Menu = Menu {
    title: "Insert",
    operations: &[
        INSERT_DESIGN.without_icon(),
        INSERT_BOARD.without_icon(),
        INSERT_CAD_FILE,
        form(
            "file.insert_mesh",
            "Mesh",
            &[field("path", "File", Input::File(&["stl", "obj", "3mf"]))],
        ),
        form(
            "canvas.insert",
            "Image",
            &[
                IMAGE_FILE,
                field("plane", "On", Input::Plane).first("XY"),
                value("width", "Width", "100"),
                field("center", "Middle X, Y", Input::Vector).first("0, 0"),
                field("angle", "Angle", Input::Degrees).first("0"),
                value("opacity", "Opacity, 0 to 1", "0.5"),
                option("flip", "Mirror"),
            ],
        ),
        form(
            "canvas.decal",
            "Decal",
            &[
                IMAGE_FILE,
                pick("face", "Flat Face", Target::Face),
                value("width", "Width", "20"),
                field("angle", "Angle", Input::Degrees).first("0"),
                option("flip", "Mirror"),
            ],
        ),
        form(
            "canvas.edit",
            "Edit Image",
            &[
                field("canvas", "Image", Input::Name(Source::Pictures)),
                field("width", "Width", Input::Value).optional(),
                field("center", "Middle X, Y", Input::Vector).optional(),
                field("angle", "Angle", Input::Degrees).optional(),
                field("opacity", "Opacity, 0 to 1", Input::Value).optional(),
            ],
        ),
        form(
            "pointcloud.insert",
            "3D Scan",
            &[
                field(
                    "path",
                    "File",
                    Input::File(&["ply", "pcd", "e57", "xyz", "pts", "asc"]),
                ),
                field(
                    "units",
                    "Made in",
                    Input::Choice(&["mm", "cm", "m", "in", "ft"]),
                )
                .optional(),
                field("up", "Up in the File", Input::Choice(&["z", "y"])).first("z"),
                option("center", "Move to the Middle"),
            ],
        ),
        form(
            "pointcloud.edit",
            "Edit 3D Scan",
            &[
                SCAN,
                field(
                    "color_by",
                    "Colors",
                    Input::Choice(&["file", "height", "single"]),
                )
                .optional(),
                field("point_size", "Size of a Point", Input::Value).optional(),
            ],
        ),
        form(
            "scan.align",
            "Lay 3D Scan Flat",
            &[
                SCAN,
                field("plane.points", "Three Points on the Flat", {
                    Input::PickSome(Target::Scanned, 3)
                }),
                pick("origin", "Point at the Middle", Target::Scanned),
                pick("direction.from", "Line along X, Start", Target::Scanned),
                pick("direction.to", "Line along X, End", Target::Scanned),
            ],
        ),
        STANDARD_PART.without_icon(),
        form(
            "gear.insert",
            "Gear",
            &[
                value("module", "Module", "1"),
                value("teeth", "Teeth", "20"),
                value("face_width", "Width", "5"),
                value("bore_diameter", "Bore", "5"),
                option("internal", "Teeth Inside"),
            ],
        ),
        form(
            "shaft_spline.insert",
            "Splined Shaft",
            &[
                pick("shaft_face", "Round Shaft", Target::Face),
                field("type", "Teeth", Input::Choice(&["involute"])).first("involute"),
                value("teeth", "Number of Teeth", "18"),
                value("module", "Module", "1"),
                value("length", "Length", "15"),
                value("side_clearance", "Clearance at Sides", "0.05"),
                value("tip_clearance", "Clearance at Tips", "0.1"),
            ],
        ),
    ],
};

pub const SEND_TO_SLICER: &str = "file.send_to_slicer";
pub const BILL: &str = "assembly.bom";
pub const STANDARD_PARTS: &str = "parts.fastener";
/// Screws, nuts, bearings, and what else is made to a standard.
const STANDARD_PART: Operation = form(
    STANDARD_PARTS,
    "Standard Part",
    &[
        field("family", "Kind", Input::Name(Source::StandardParts)).first("socket_head_cap_screw"),
        field("size", "Size", Input::PartSize).optional(),
        field("length", "Length", Input::PartLength).optional(),
        pick_many("at", "Holes or Flat Faces", Target::Seat).optional(),
        field("material", "Material", Input::Name(Source::Materials)).optional(),
        option("flip", "Flip"),
    ],
)
.icon(IconName::Screw);
const JOINTS: &[&str] = &[
    "rigid",
    "revolute",
    "slider",
    "cylindrical",
    "pin_slot",
    "planar",
    "ball",
];

const CHARACTERISTICS: &[&str] = &[
    "flatness",
    "straightness",
    "roundness",
    "cylindricity",
    "parallelism",
    "perpendicularity",
    "angularity",
    "surface_profile",
    "line_profile",
    "circular_runout",
    "total_runout",
];

const ANNOTATE: Menu = Menu {
    title: "Annotate",
    operations: &[
        form(
            "note.add",
            "Note",
            &[
                pick("anchor", "Place", Target::Face),
                field("text", "Text", Input::Value),
            ],
        ),
        form(
            "annotation.datum.add",
            "Datum",
            &[
                pick("controls.face", "Face", Target::Face),
                option("letters", "Letter"),
            ],
        ),
        form(
            "annotation.frame.add",
            "Tolerance",
            &[
                pick("controls.face", "Face", Target::Face),
                field("characteristic", "Of Its", Input::Choice(CHARACTERISTICS)).first("flatness"),
                value("tolerance_mm", "Tolerance (mm)", "0.1"),
                option("datums", "Measured from Datums"),
            ],
        ),
        form(
            "markup.add",
            "Mark for Review",
            &[
                pick("at", "Place", Target::Face),
                field("text", "What to Look At", Input::Value),
                option("by", "From"),
            ],
        ),
    ],
};

const INSPECT: Menu = Menu {
    title: "Inspect",
    operations: &[
        report("measure", "Size and Volume"),
        report("inspect.center_of_mass", "Center of Mass"),
        report("inspect.interference", "Interference"),
        report(BILL, "Bill of Materials").icon(IconName::ListTree),
        check(
            "inspect.minimum_radius",
            "Tightest Radius",
            &[FACES.optional(), EDGES.optional()],
        ),
        check(
            "inspect.continuity",
            "Smoothness across Edges",
            &[BODY.optional(), EDGES.optional()],
        ),
        check(
            "inspect.socket_reach",
            "Room for a Socket",
            &[
                pick("edge", "Round Edge", Target::Edge),
                value("diameter", "Socket Diameter", "20"),
                value("length", "Socket Length", "50"),
                option("flip", "Other Side"),
            ],
        ),
        check(
            "inspect.thickness",
            "Wall Thickness for 3D Printing",
            &[value("min", "Thinnest Wall", "1")],
        ),
        check(
            "inspect.overhang.report",
            "Overhangs for 3D Printing",
            &[value("angle", "Steepest Angle from Vertical", "45")],
        ),
        form(
            SEND_TO_SLICER,
            "Send to Slicer",
            &[
                field("slicer", "Program", Input::Name(Source::Slicers)),
                BODIES,
            ],
        ),
        report(SURFACE_TYPES, "Kinds of Faces"),
        check(
            ACCESSIBILITY,
            "Reach of a Tool",
            &[field("direction", "Tool Comes From", Input::Direction).first("Z")],
        ),
        check(
            "inspect.curvature_comb",
            "Curvature Comb",
            &[EDGES.optional(), FACES.optional()],
        ),
        check(
            "inspect.isocurve",
            "Lines along a Face",
            &[FACES, value("count", "Lines Each Way", "8")],
        ),
        check(
            CONTROL_NET,
            "Control Points of a Face",
            &[field("faces", "Face", Input::PickSome(Target::Face, 1))],
        ),
    ],
};

/// The groups of tools for a part. An open sketch has [`SKETCH`] instead.
///
/// The menus are in the order that SolidCraft and Fusion have them in: what
/// makes shapes, what changes them, what helps to place them, what measures
/// them and what comes from files. An assembly starts with what comes in.
pub const GROUPS: &[Group] = &[
    Group {
        title: "Model",
        menus: &[
            CREATE, MODIFY, PATTERN, CONSTRUCT, INSPECT, ANNOTATE, INSERT,
        ],
    },
    Group {
        title: "Surface",
        menus: &[
            SURFACE_CREATE,
            SURFACE_MODIFY,
            FREEFORM,
            CONSTRUCT,
            INSPECT,
            ANNOTATE,
            INSERT,
        ],
    },
    Group {
        title: "Sheet, Plastic & Frame",
        menus: &[
            SHEET, PLASTIC, FRAME, WELD, CONSTRUCT, INSPECT, ANNOTATE, INSERT,
        ],
    },
    Group {
        title: "Assemble",
        menus: &[
            COMPONENTS,
            JOINTS_MENU,
            PLACE,
            MOTION,
            EXPLODE,
            INSPECT,
            ANNOTATE,
        ],
    },
];

const ENTITIES: Field = pick_many("entities", "Curves and Points", Target::SketchEntity);
const FIRST_ENTITY: Field = pick("a", "First", Target::SketchEntity);
const SECOND_ENTITY: Field = pick("b", "Second", Target::SketchEntity);
const FIRST_CURVE: Field = pick("a", "First Curve", Target::Curve);
const SECOND_CURVE: Field = pick("b", "Second Curve", Target::Curve);
const LINE: Field = pick("line", "Line", Target::Curve);
const CORNER: Field = pick("point", "Corner", Target::SketchPoint);

use Step::{Across, Band, Corner, Direction, Distance, Point, Points, Vertex};

pub const SKETCH: Group = Group {
    title: "Sketch",
    menus: &[
        Menu {
            title: "Draw",
            operations: &[
                draw("sketch.line", "Line", Shape::Line, &[Points("points", 2)])
                    .icon(IconName::SketchLine),
                draw(
                    "sketch.line.midpoint",
                    "Line from Midpoint",
                    Shape::MidpointLine,
                    &[Point("mid"), Point("end")],
                ),
                draw(
                    "sketch.circle.center",
                    "Circle",
                    Shape::Circle,
                    &[Point("center"), Distance("radius")],
                )
                .icon(IconName::SketchCircle),
                draw(
                    "sketch.circle.two_point",
                    "Circle from Two Points",
                    Shape::CircleAcross,
                    &[Point("p0"), Point("p1")],
                ),
                draw(
                    "sketch.circle.three_point",
                    "Circle from Three Points",
                    Shape::CircleThrough,
                    &[Point("p0"), Point("p1"), Point("p2")],
                ),
                draw(
                    "sketch.arc.three_point",
                    "Arc",
                    Shape::ArcThrough,
                    &[Point("start"), Point("end"), Point("through")],
                )
                .icon(IconName::SketchArc),
                draw(
                    "sketch.arc.center_point",
                    "Arc from Center",
                    Shape::ArcAround,
                    &[Point("center"), Point("start"), Point("end")],
                ),
                instant(
                    "sketch.arc.tangent",
                    "Tangent Arc",
                    &[
                        pick("start", "End of a Line or Arc", Target::SketchPoint),
                        pick("end", "End of the Arc", Target::Spot),
                    ],
                ),
                form(
                    "sketch.circle.two_tangent",
                    "Circle Touching Two Curves",
                    &[
                        field("curves", "Curves", Input::PickSome(Target::Curve, 2)),
                        NEAR,
                        value("radius", "Radius", "5"),
                    ],
                ),
                instant(
                    "sketch.circle.three_tangent",
                    "Circle Touching Three Curves",
                    &[
                        field("curves", "Curves", Input::PickSome(Target::Curve, 3)),
                        NEAR,
                    ],
                ),
                draw(
                    "sketch.ellipse",
                    "Ellipse",
                    Shape::Ellipse,
                    &[Point("center"), Point("major"), Distance("minor_radius")],
                ),
                draw(
                    "sketch.spline.fit_point",
                    "Spline",
                    Shape::Spline,
                    &[Points("points", usize::MAX)],
                )
                .icon(IconName::SketchSpline),
                draw(
                    "sketch.spline.control_point",
                    "Spline from Control Points",
                    Shape::ControlSpline(3),
                    &[Points("points", usize::MAX)],
                ),
                draw(
                    "sketch.spline.control_point_5",
                    "Smoother Spline from Control Points",
                    Shape::ControlSpline(5),
                    &[Points("points", usize::MAX)],
                ),
                draw(
                    "sketch.conic",
                    "Conic Curve",
                    Shape::Conic,
                    &[Point("start"), Point("end"), Point("apex")],
                ),
                form(
                    "sketch.blend_curve",
                    "Blend between Two Curves",
                    &[
                        pick("a", "First End", Target::SketchPoint),
                        pick("b", "Second End", Target::SketchPoint),
                        option("continuity", "Smoothness"),
                    ],
                ),
                form(
                    "sketch.equation_curve",
                    "Curve from Equations",
                    &[
                        value("x", "X of t", "10 * cos(t rad)"),
                        value("y", "Y of t", "5 * sin(t rad)"),
                        value("start", "t from", "0"),
                        value("end", "t to", "3"),
                    ],
                ),
                draw("sketch.point", "Point", Shape::Line, &[Point("point")]),
                form(
                    "sketch.point.divide",
                    "Points along a Curve",
                    &[
                        pick_many("curves", "Curves", Target::Curve),
                        value("segments", "Pieces", "4"),
                    ],
                ),
                form(
                    "sketch.text",
                    "Text",
                    &[
                        value("text", "Text", "Text"),
                        field("at", "Position X, Y", Input::Vector).first("0, 0"),
                        value("height", "Height", "10"),
                    ],
                ),
            ],
        },
        Menu {
            title: "Shapes",
            operations: &[
                draw(
                    RECTANGLE,
                    "Rectangle",
                    Shape::Rectangle,
                    &[Point("p0"), Point("p1")],
                )
                .icon(IconName::Rectangle),
                draw(
                    "sketch.rectangle.center",
                    "Rectangle from Center",
                    Shape::CenterRectangle,
                    &[Point("center"), Point("corner")],
                ),
                draw(
                    "sketch.rectangle.three_point",
                    "Rectangle from Three Points",
                    Shape::TiltedRectangle,
                    &[Point("p0"), Point("p1"), Point("p2")],
                ),
                draw(
                    "sketch.rectangle.edge_center",
                    "Rectangle from Middle of an Edge",
                    Shape::EdgeRectangle,
                    &[Point("anchor"), Direction("direction"), Point("corner")],
                ),
                draw(
                    "sketch.rectangle.rounded",
                    "Rounded Rectangle",
                    Shape::RoundedRectangle,
                    &[Point("p0"), Point("p1"), Corner("radius")],
                ),
                draw(
                    "sketch.polygon.inscribed",
                    "Polygon",
                    Shape::Polygon,
                    &[Point("center"), Vertex("radius", "angle")],
                ),
                draw(
                    "sketch.polygon.circumscribed",
                    "Polygon around a Circle",
                    Shape::PolygonAround,
                    &[Point("center"), Vertex("radius", "angle")],
                ),
                draw(
                    "sketch.polygon.edge",
                    "Polygon from One Side",
                    Shape::PolygonOnSide,
                    &[Point("p0"), Point("p1")],
                ),
                draw(
                    "sketch.slot.center_to_center",
                    "Slot",
                    Shape::Slot,
                    &[Point("p0"), Point("p1"), Across("width")],
                ),
                draw(
                    "sketch.slot.overall",
                    "Slot by Overall Length",
                    Shape::SlotOverall,
                    &[Point("p0"), Point("p1"), Across("width")],
                ),
                draw(
                    "sketch.slot.center_point",
                    "Slot from Center",
                    Shape::SlotFromCenter,
                    &[Point("center"), Point("end"), Across("width")],
                ),
                draw(
                    "sketch.slot.arc_three_point",
                    "Arc Slot",
                    Shape::ArcSlotThrough,
                    &[
                        Point("start"),
                        Point("end"),
                        Point("through"),
                        Band("width"),
                    ],
                ),
                draw(
                    "sketch.slot.arc_center",
                    "Arc Slot from Center",
                    Shape::ArcSlotAround,
                    &[Point("center"), Point("start"), Point("end"), Band("width")],
                ),
            ],
        },
        Menu {
            title: "Construction",
            operations: &[
                instant(
                    "sketch.construction",
                    "Construction Line On or Off",
                    &[pick_many("curves", "Curves", Target::Curve)],
                ),
                instant(
                    "sketch.centerline",
                    "Centerline On or Off",
                    &[pick_many("curves", "Lines", Target::Curve)],
                ),
                instant("sketch.crosshairs", "Lines through the Origin", &[]),
                draw(
                    "sketch.construction_line",
                    "Through Two Points",
                    Shape::Line,
                    &[Point("at"), Point("through")],
                ),
                draw(
                    "sketch.construction_line.horizontal",
                    "Horizontal",
                    Shape::Line,
                    &[Point("at")],
                ),
                draw(
                    "sketch.construction_line.vertical",
                    "Vertical",
                    Shape::Line,
                    &[Point("at")],
                ),
                form(
                    "sketch.construction_line.angle",
                    "At an Angle",
                    &[THROUGH, value("angle", "Angle", "45")],
                ),
                instant(
                    "sketch.construction_line.parallel",
                    "Parallel",
                    &[pick("curve", "Line", Target::Curve), THROUGH],
                ),
                instant(
                    "sketch.construction_line.perpendicular",
                    "Perpendicular",
                    &[pick("curve", "Line", Target::Curve), THROUGH],
                ),
                instant(
                    "sketch.construction_line.tangent_external",
                    "Tangent through a Point",
                    &[
                        pick("curve", "Side of a Circle or Arc", Target::CurveNear),
                        THROUGH,
                    ],
                ),
                instant(
                    "sketch.construction_line.tangent_at",
                    "Tangent at a Point of a Curve",
                    &[pick("curve", "Place on a Curve", Target::CurveAt)],
                ),
                instant(
                    "sketch.construction_line.tangent_two",
                    "Tangent to Two Curves",
                    &[
                        pick("curve", "First Curve", Target::Curve),
                        pick("curve2", "Second Curve", Target::Curve),
                        pick("at", "Side", Target::Spot),
                    ],
                ),
                instant(
                    "sketch.construction_line.bisector",
                    "Halfway between Two Lines",
                    &[
                        pick("curve", "First Line", Target::Curve),
                        pick("curve2", "Second Line", Target::Curve),
                        pick("at", "Side", Target::Spot),
                    ],
                ),
            ],
        },
        Menu {
            title: "Constrain",
            operations: &[
                form(
                    DIMENSION,
                    "Dimension",
                    &[ENTITIES, field("value", "Value", Input::Value).optional()],
                )
                .icon(IconName::Dimension),
                instant(
                    "sketch.constraint.horizontal_vertical",
                    "Horizontal or Vertical",
                    &[LINE],
                ),
                instant("sketch.constraint.horizontal", "Horizontal", &[LINE]),
                instant("sketch.constraint.vertical", "Vertical", &[LINE]),
                instant(
                    "sketch.constraint.coincident",
                    "Coincident",
                    &[FIRST_ENTITY, SECOND_ENTITY],
                ),
                instant(
                    "sketch.constraint.parallel",
                    "Parallel",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.perpendicular",
                    "Perpendicular",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.tangent",
                    "Tangent",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.equal",
                    "Equal",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.concentric",
                    "Concentric",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.collinear",
                    "Collinear",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.curvature",
                    "Same Curvature",
                    &[FIRST_CURVE, SECOND_CURVE],
                ),
                instant(
                    "sketch.constraint.midpoint",
                    "Midpoint",
                    &[pick("point", "Point", Target::SketchPoint), LINE],
                ),
                instant(
                    "sketch.constraint.symmetry",
                    "Symmetry",
                    &[
                        FIRST_ENTITY,
                        SECOND_ENTITY,
                        pick("line", "Middle Line", Target::Curve),
                    ],
                ),
                instant(
                    "sketch.constraint.fix",
                    "Fix or Release",
                    &[pick("entity", "Curve or Point", Target::SketchEntity)],
                ),
                form(
                    "sketch.constraint.polygon",
                    "Regular Polygon",
                    &[pick_many("lines", "Lines", Target::Curve)],
                ),
                form(
                    "sketch.constrainer",
                    "Constrain as It Nearly Is",
                    &[ENTITIES],
                ),
                instant("sketch.auto_constrain", "Constrain Automatically", &[]),
                instant(
                    "sketch.auto_constrain_from_datum",
                    "Constrain from the Origin",
                    &[],
                ),
                instant("sketch.finish_auto_constrain", "Constrain and Finish", &[]),
                report("sketch.inspect", "Check the Sketch"),
            ],
        },
        Menu {
            title: "Modify",
            operations: &[
                instant(
                    "sketch.trim",
                    "Trim",
                    &[pick("curve", "Piece to Remove", Target::CurveAt)],
                )
                .icon(IconName::Scissors),
                instant(
                    "sketch.extend",
                    "Extend",
                    &[pick("curve", "End to Extend", Target::CurveAt)],
                ),
                instant(
                    "sketch.break",
                    "Break",
                    &[pick("curve", "Piece to Break Off", Target::CurveAt)],
                ),
                form(
                    "sketch.fillet",
                    "Fillet",
                    &[CORNER, value("radius", "Radius", "2")],
                )
                .icon(IconName::Fillet),
                form(
                    "sketch.chamfer.equal_distance",
                    "Chamfer",
                    &[CORNER, value("distance", "Distance", "2")],
                ),
                form(
                    "sketch.chamfer.two_distance",
                    "Chamfer from Two Distances",
                    &[
                        CORNER,
                        value("distance", "First Distance", "2"),
                        value("distance2", "Second Distance", "3"),
                    ],
                ),
                form(
                    "sketch.chamfer.distance_angle",
                    "Chamfer from Distance and Angle",
                    &[
                        CORNER,
                        value("distance", "Distance", "2"),
                        value("angle", "Angle", "30"),
                    ],
                ),
                instant(
                    "sketch.merge_lines",
                    "Merge Lines",
                    &[field("curves", "Lines", Input::PickSome(Target::Curve, 2))],
                ),
                form(
                    "sketch.offset",
                    "Offset",
                    &[
                        pick_many("curves", "Curves", Target::Curve),
                        value("distance", "Distance", "2"),
                    ],
                ),
                form(
                    "sketch.mirror",
                    "Mirror",
                    &[ENTITIES, pick("line", "Middle Line", Target::Curve)],
                ),
                form(
                    "sketch.pattern.rectangular",
                    "Rectangular Pattern",
                    &[
                        ENTITIES,
                        value("count", "Count", "3"),
                        value("spacing", "Spacing", "10"),
                        option("count2", "Second Count"),
                        option("spacing2", "Second Spacing"),
                    ],
                ),
                form(
                    "sketch.pattern.circular",
                    "Circular Pattern",
                    &[
                        ENTITIES,
                        pick("center", "Center", Target::SketchPoint),
                        value("count", "Count", "4"),
                    ],
                ),
                form(
                    "sketch.move",
                    "Move or Copy",
                    &[
                        ENTITIES,
                        field("translate", "Distance X, Y", Input::Vector).first("10, 0"),
                        option("copy", "Copy"),
                    ],
                ),
                form(
                    "sketch.scale",
                    "Scale",
                    &[ENTITIES, value("factor", "Factor", "2")],
                ),
                form(
                    "sketch.transform",
                    "Turn, Scale and Move",
                    &[
                        ENTITIES,
                        value("angle", "Angle", "90"),
                        option("factor", "Scale"),
                        field("translate", "Distance X, Y", Input::Vector).optional(),
                    ],
                ),
                form(
                    "sketch.group.make",
                    "Group",
                    &[
                        pick_many("curves", "Curves", Target::Curve),
                        option("name", "Name"),
                    ],
                ),
                instant("sketch.delete", "Delete", &[ENTITIES]),
                instant("sketch.cancel", "Leave without Changes", &[]),
            ],
        },
        Menu {
            title: "Insert",
            operations: &[
                form(
                    "sketch.spline.fit_tolerance",
                    "Spline near Points from a File",
                    &[
                        field("points", "Points (CSV)", Input::Points),
                        value("tolerance", "Farthest from a Point", "0.01"),
                        option("periodic", "Closed"),
                    ],
                ),
                form(
                    "sketch.spline.control_knots",
                    "Spline from Control Points and Knots",
                    &[
                        field("points", "Control Points (CSV)", Input::Points),
                        value("degree", "Degree", "3"),
                        field("knots", "Knots", Input::Vector),
                    ],
                ),
                form(
                    "surface.offset_curve",
                    "Offset Edge on a Face",
                    &[
                        pick("face", "Face", Target::Face),
                        pick("from.edge", "Edge of the Face", Target::Edge),
                        value("distance", "Distance", "2"),
                    ],
                ),
                form(
                    "sketch.insert_svg",
                    "SVG Drawing",
                    &[field("path", "File", Input::File(&["svg"]))],
                ),
                form(
                    "sketch.insert_dxf",
                    "DXF Drawing",
                    &[field("path", "File", Input::File(&["dxf"]))],
                ),
                form(
                    "sketch.project",
                    "Project from Part",
                    &[pick_many("refs", "Faces and Edges", Target::Geometry)],
                ),
                form(
                    "sketch.include_3d",
                    "Include Edges in 3D",
                    &[pick_many("refs", "Edges", Target::Geometry)],
                ),
                form(
                    "sketch.helix",
                    "Helix Around Shaft",
                    &[
                        pick("face", "Round Face", Target::Face),
                        value("turns", "Turns", "5"),
                        option("pitch", "Pitch"),
                    ],
                ),
                form(
                    "sketch.intersect",
                    "Section of the Part",
                    &[pick_many("refs", "Faces and Edges", Target::Crossing)],
                ),
                form(
                    "sketch.intersection_curve",
                    "Where Two Surfaces Meet",
                    &[
                        pick("a", "Face or Other Curve", Target::Meeting),
                        pick("b", "Face or Other Curve", Target::Meeting),
                    ],
                ),
                form(
                    "sketch.project_to_surface",
                    "Project onto Face",
                    &[
                        FACE,
                        pick_many("curves", "Curves of Other Sketches", Target::OtherCurve),
                    ],
                ),
                form(
                    "sketch.isoparametric_curve",
                    "Curve along Face",
                    &[
                        FACE,
                        field("direction", "Direction", Input::Choice(&["u", "v"])).first("u"),
                    ],
                ),
                form(
                    "sketch.spun_profile",
                    "Outline of a Turned Body",
                    &[
                        BODY,
                        field("axis", "Axis", Input::Choice(&["X", "Y", "Z"])).first("Z"),
                    ],
                ),
                form(
                    "sketch.fit_curves_to_section",
                    "Trace the Section of a Body",
                    &[BODY],
                ),
                form(
                    "sketch.insert_airfoil",
                    "Airfoil",
                    &[
                        field("path", "File", Input::File(&["dat", "txt"])),
                        value("chord", "Chord", "100"),
                    ],
                ),
            ],
        },
    ],
};

pub fn operations() -> impl Iterator<Item = &'static Operation> {
    let groups = GROUPS.iter().chain([&SKETCH]);
    groups.flat_map(|group| group.menus.iter().flat_map(|menu| menu.operations))
}

pub fn operation(command: &str) -> Option<&'static Operation> {
    operations().find(|operation| operation.command == command)
}
