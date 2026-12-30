//! Workbenches for studies: Control Design, Wing Design, Propeller Design, and
//! Heat Transfer.
//! A study is a list of values, and charts of what follows from them.

mod export;
mod files;
mod frame;
mod optimise;
mod space;
#[cfg(target_os = "macos")]
mod space_renderer;
mod space_view;
mod study_canvas;
mod tunnel;

use std::{path::Path, sync::Arc};

use engineering_engine::{
    EngineAdapter,
    simulator::{CONTROLLERS, HEAT_ESTIMATES, PROPELLERS, Program, Simulator, WINGS},
};
use engineering_workbench::Discipline;
use futures::FutureExt as _;
use gpui::{App, actions};
use workspace::WorkbenchKind;

pub use study_canvas::StudyCanvas;

actions!(
    study_workbench,
    [
        /// Creates a new controller.
        NewController,
        /// Creates a new wing.
        NewWing,
        /// Creates a new propeller.
        NewPropeller,
        /// Creates a new heat estimate.
        NewHeatEstimate,
        /// Lets the fluid in the wind tunnel flow, or holds it still.
        ToggleRunning,
        /// Shows what the study can become.
        Export,
        /// Starts a propeller from this wing, or a wing from this propeller.
        TransferDesign,
        /// Looks for the controller that reaches the goals best.
        OptimiseController,
    ]
);

/// Another kind of study that can begin with what this one has.
pub struct Transfer {
    pub label: &'static str,
    pub note: &'static str,
    pub kind: WorkbenchKind,
}

/// One kind of study.
pub trait Study: 'static {
    const DISCIPLINE: Discipline;
    const NAME: &'static str;
    const PANEL_TITLE: &'static str;
    const EXPORT_LABEL: &'static str;
    const EXPORT_NOTE: &'static str;
    const EXPORT_BUTTON: &'static str;
    /// The command of the engine that describes what is created.
    const EXPORT_COMMAND: &'static str;
    /// Ways to find values without trying: the names that a person and the
    /// engine use.
    const TUNINGS: &'static [(&'static str, &'static str)];
    /// Whether the engine can look for the best values itself.
    const CAN_OPTIMISE: bool = false;
    /// Whether it has an aerofoil, and can be compared with other designs.
    const HAS_AEROFOIL: bool = false;
    const TRANSFER: Option<Transfer> = None;
}

pub struct Control;
pub struct Wing;
pub struct Propeller;
pub struct Heat;

fn engine(
    program: &'static Program,
    design: &Path,
) -> (Arc<dyn EngineAdapter>, std::path::PathBuf) {
    let file = design.to_path_buf();
    (Arc::new(Simulator::locate(program, file.clone())), file)
}

impl Study for Control {
    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::ControlDesign,
        engine_for: |design, _| Ok(engine(&CONTROLLERS, design)),
        reads_extension: |extension| extension == "control",
    };
    const NAME: &'static str = "ControlView";
    const PANEL_TITLE: &'static str = "Controller";
    const EXPORT_LABEL: &'static str = "Export Controller";
    const EXPORT_NOTE: &'static str = "Choose what the controller is built from. This creates new files, and the design stays as it is.";
    const EXPORT_BUTTON: &'static str = "Create Files…";
    const EXPORT_COMMAND: &'static str = "export";
    const TUNINGS: &'static [(&'static str, &'static str)] = &[
        ("Calm: No Overshoot", "calm"),
        ("Balanced", "balanced"),
        ("Fast", "fast"),
    ];
    const CAN_OPTIMISE: bool = true;
}

const TRANSFER_NOTE: &str = "This creates a new file. The design stays as it is, and later changes do not reach the other one.";
const PART_NOTE: &str = "This creates a new part file. The design stays as it is.";

impl Study for Wing {
    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::WingDesign,
        engine_for: |design, _| Ok(engine(&WINGS, design)),
        reads_extension: |extension| extension == "wing",
    };
    const NAME: &'static str = "WingView";
    const TRANSFER: Option<Transfer> = Some(Transfer {
        label: "Make a Propeller",
        note: TRANSFER_NOTE,
        kind: WorkbenchKind::PropellerDesign,
    });
    const PANEL_TITLE: &'static str = "Wing";
    const HAS_AEROFOIL: bool = true;
    const EXPORT_LABEL: &'static str = "Apply to 3D";
    const EXPORT_NOTE: &'static str = PART_NOTE;
    const EXPORT_BUTTON: &'static str = "Create Part…";
    const EXPORT_COMMAND: &'static str = "solid";
    const TUNINGS: &'static [(&'static str, &'static str)] = &[];
}

impl Study for Propeller {
    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::PropellerDesign,
        engine_for: |design, _| Ok(engine(&PROPELLERS, design)),
        reads_extension: |extension| extension == "propeller",
    };
    const NAME: &'static str = "PropellerView";
    const TRANSFER: Option<Transfer> = Some(Transfer {
        label: "Make a Wing",
        note: TRANSFER_NOTE,
        kind: WorkbenchKind::WingDesign,
    });
    const PANEL_TITLE: &'static str = "Propeller";
    const HAS_AEROFOIL: bool = true;
    const EXPORT_LABEL: &'static str = "Apply to 3D";
    const EXPORT_NOTE: &'static str = PART_NOTE;
    const EXPORT_BUTTON: &'static str = "Create Part…";
    const EXPORT_COMMAND: &'static str = "solid";
    const TUNINGS: &'static [(&'static str, &'static str)] = &[];
}

impl Study for Heat {
    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::HeatTransfer,
        engine_for: |design, _| Ok(engine(&HEAT_ESTIMATES, design)),
        reads_extension: |extension| extension == "heat",
    };
    const NAME: &'static str = "HeatView";
    const PANEL_TITLE: &'static str = "Heat";
    const EXPORT_LABEL: &'static str = "Apply to 3D";
    const EXPORT_NOTE: &'static str = PART_NOTE;
    const EXPORT_BUTTON: &'static str = "Create Part…";
    const EXPORT_COMMAND: &'static str = "solid";
    const TUNINGS: &'static [(&'static str, &'static str)] = &[
        ("Smallest Heat Sink on This Base", "sink"),
        ("Slowest Fan for This Heat Sink", "fan"),
    ];
}

pub fn init(cx: &mut App) {
    macro_rules! register {
        ($($study:ident, $action:ident, $program:ident, $extension:literal;)*) => {
            $(engineering_workbench::register::<StudyCanvas<$study>, $action>(
                |chosen, _| {
                    async move {
                        let file = chosen.with_extension($extension);
                        $program.create_design(&file)?;
                        Ok(vec![file])
                    }
                    .boxed()
                },
                cx,
            );)*
        };
    }
    register! {
        Control, NewController, CONTROLLERS, "control";
        Wing, NewWing, WINGS, "wing";
        Propeller, NewPropeller, PROPELLERS, "propeller";
        Heat, NewHeatEstimate, HEAT_ESTIMATES, "heat";
    }
}
