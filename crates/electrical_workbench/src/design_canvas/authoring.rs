use engineering_engine::solidcraft::{create_board_model, export_board};
use engineering_workbench::{SearchChoice, SearchPicker, open_files, search_picker};
use workspace::Workspace;

use super::{
    editing::{Edit, nanometres, snapped},
    routing::Route,
    *,
};

const SEARCH_LIMIT: usize = 100;
const POWER_LIBRARY: &str = "power";
const OUTLINE_LAYER: &str = "Edge.Cuts";
/// How close a click has to be to an item to end a wire there, in millimetres.
/// Both are on the grid, so this only allows for rounding.
const CONNECTION_REACH: f32 = 0.01;

actions!(
    electrical_workbench,
    [
        /// Places a symbol on a schematic, or a footprint on a board.
        PlacePart,
        /// Places a power symbol, such as ground or a supply voltage.
        PlacePower,
        /// Draws wires on a schematic, or routes tracks on a board, from click
        /// to click.
        DrawWire,
        /// Places a label that names a net.
        PlaceLabel,
        /// Marks pins that are meant to stay unconnected.
        PlaceNoConnect,
        /// Chooses the footprint of the selected symbol.
        ChooseFootprint,
        /// Draws the outline of the board as a rectangle.
        DrawOutline,
        /// Brings the parts and nets of the schematic to the board.
        UpdateFromSchematic,
        /// Opens the board as a solid model in Mechanical CAD.
        OpenIn3D,
        /// Writes the solid model of the board to a STEP file.
        ExportBoard,
    ]
);

/// What the next click does, instead of selecting.
pub(super) struct ActiveTool {
    pub(super) kind: ToolKind,
    /// The point under the mouse, on the grid. The router finds the pads near
    /// the mouse by itself, and gets the exact point.
    pub(super) pointer: Option<[f32; 2]>,
    /// Where the pointer was for the preview that the canvas shows.
    previewed_at: Option<[f32; 2]>,
    _preview: Task<()>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum ToolKind {
    Place(Placement),
    /// The corners of a wire that is not finished.
    Wire(Vec<[f32; 2]>),
    /// The first corner.
    Outline(Option<[f32; 2]>),
    Route(Route),
    /// The corners of a copper area that is not finished.
    Area {
        net: SharedString,
        corners: Vec<[f32; 2]>,
    },
}

/// An item that follows the mouse until a click places it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Placement {
    item: PlacedItem,
    quarter_turns: u8,
    mirror: Option<Mirror>,
    is_on_back: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum PlacedItem {
    Symbol(SharedString),
    Footprint(SharedString),
    Label(SharedString),
    NoConnect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mirror {
    X,
    Y,
}

impl Placement {
    pub(super) fn new(item: PlacedItem) -> Self {
        Self {
            item,
            quarter_turns: 0,
            mirror: None,
            is_on_back: false,
        }
    }

    fn turn(&mut self, edit: Edit) {
        match edit {
            Edit::Rotate { clockwise } => {
                let turns = if clockwise { 3 } else { 1 };
                self.quarter_turns = (self.quarter_turns + turns) % 4;
            }
            Edit::Mirror { left_to_right } => {
                let mirror = if left_to_right { Mirror::Y } else { Mirror::X };
                self.mirror = match self.mirror {
                    None => Some(mirror),
                    Some(current) if current == mirror => None,
                    // Mirrored both ways is turned by half.
                    Some(_) => {
                        self.quarter_turns = (self.quarter_turns + 2) % 4;
                        None
                    }
                };
            }
            Edit::FlipSide => self.is_on_back = !self.is_on_back,
            Edit::Delete | Edit::Move(_) => {}
        }
    }

    fn command(&self, at: [f32; 2]) -> (&'static str, Value) {
        let at = nanometres(at);
        let angle = u32::from(self.quarter_turns) * 90;
        match &self.item {
            PlacedItem::Symbol(name) => {
                let mirror = match self.mirror {
                    None => "none",
                    Some(Mirror::X) => "x",
                    Some(Mirror::Y) => "y",
                };
                let arguments =
                    json!({ "lib_id": name, "at": at, "angle": angle, "mirror": mirror });
                ("symbol_place", arguments)
            }
            PlacedItem::Footprint(name) => {
                let side = if self.is_on_back { "back" } else { "front" };
                let arguments =
                    json!({ "footprint": name, "at": at, "orientation": angle, "side": side });
                ("board_place_footprint", arguments)
            }
            PlacedItem::Label(text) => {
                let orientation = match self.quarter_turns {
                    0 => "right",
                    1 => "up",
                    2 => "left",
                    _ => "down",
                };
                let arguments = json!({ "text": text, "at": at, "orientation": orientation });
                ("label_add", arguments)
            }
            PlacedItem::NoConnect => ("no_connect_add", json!({ "at": at })),
        }
    }
}

/// Adds a horizontal and a vertical line to a wire, the longer one first.
fn extend_wire(points: &mut Vec<[f32; 2]>, to: [f32; 2]) {
    let Some(&from) = points.last() else {
        points.push(to);
        return;
    };
    let is_wide = (to[0] - from[0]).abs() >= (to[1] - from[1]).abs();
    let corner = if is_wide {
        [to[0], from[1]]
    } else {
        [from[0], to[1]]
    };
    for point in [corner, to] {
        if points.last() != Some(&point) {
            points.push(point);
        }
    }
}

impl ToolKind {
    /// The command that draws what a click at a point would finish.
    fn command(&self, at: [f32; 2]) -> Option<(&'static str, Value)> {
        match self {
            ToolKind::Place(placement) => Some(placement.command(at)),
            ToolKind::Wire(points) => {
                let mut points = points.clone();
                extend_wire(&mut points, at);
                (points.len() > 1).then(|| wire_command(&points))
            }
            ToolKind::Outline(start) => {
                let start = (*start)?;
                let has_area = start[0] != at[0] && start[1] != at[1];
                has_area.then(|| {
                    let (start, end) = (nanometres(start), nanometres(at));
                    let arguments = json!({ "start": start, "end": end, "layer": OUTLINE_LAYER });
                    ("board_add_rectangle", arguments)
                })
            }
            ToolKind::Route(_) | ToolKind::Area { .. } => None,
        }
    }

    fn is_for_board(&self) -> bool {
        match self {
            ToolKind::Place(placement) => matches!(placement.item, PlacedItem::Footprint(_)),
            ToolKind::Wire(_) => false,
            ToolKind::Outline(_) | ToolKind::Route(_) | ToolKind::Area { .. } => true,
        }
    }

    fn hint(&self) -> &'static str {
        match self {
            ToolKind::Place(placement) => match placement.item {
                PlacedItem::Symbol(_) => "Click to place. R turns, X and Y mirror, Escape stops.",
                PlacedItem::Footprint(_) => {
                    "Click to place. R turns, F changes the side, Escape stops."
                }
                PlacedItem::Label(_) => "Click on a wire or a pin. R turns, Escape stops.",
                PlacedItem::NoConnect => "Click on a pin. Escape stops.",
            },
            ToolKind::Wire(points) if points.is_empty() => {
                "Click where the wire starts. Escape stops."
            }
            ToolKind::Wire(_) => {
                "Click to add a corner. Click a pin or a wire, or double-click, to finish."
            }
            ToolKind::Outline(None) => "Click one corner of the board. Escape stops.",
            ToolKind::Outline(Some(_)) => "Click the opposite corner of the board.",
            ToolKind::Route(route) if route.is_started => {
                "Click to add a corner, or a pad to finish. V adds a via, / flips the corner, \
                 Backspace goes back, Escape stops."
            }
            ToolKind::Route(_) => {
                "Click a pad or a track to start. V changes the layer, Escape stops."
            }
            ToolKind::Area { .. } => {
                "Click the corners of the area. Click the first one again, or press Enter, to \
                 finish."
            }
        }
    }
}

fn wire_command(points: &[[f32; 2]]) -> (&'static str, Value) {
    let points: Vec<_> = points.iter().copied().map(nanometres).collect();
    ("wire_add", json!({ "points": points }))
}

/// The reply to `library_search`.
#[derive(Deserialize)]
struct LibraryHits {
    hits: Vec<LibraryHit>,
}

#[derive(Deserialize)]
struct LibraryHit {
    #[serde(alias = "id")]
    lib_id: SharedString,
    name: SharedString,
    library: SharedString,
    #[serde(default)]
    description: String,
}

impl From<LibraryHit> for SearchChoice {
    fn from(hit: LibraryHit) -> Self {
        let detail = if hit.description.is_empty() {
            hit.library
        } else {
            format!("{} · {}", hit.library, hit.description).into()
        };
        Self {
            id: hit.lib_id,
            label: hit.name,
            detail,
        }
    }
}

/// The reply to `footprint_candidates`.
#[derive(Deserialize)]
struct FootprintCandidates {
    footprints: Vec<LibraryHit>,
}

/// The reply to `schematic_net_navigator`.
#[derive(Deserialize)]
struct NetNames {
    nets: Vec<NetName>,
}

#[derive(Deserialize)]
struct NetName {
    name: String,
}

/// The names that a label can take: what was typed, then the nets that match.
fn label_choices(typed: &str, nets: NetNames) -> Vec<SearchChoice> {
    let typed = typed.trim();
    let choice = |name: &str, detail: &'static str| SearchChoice {
        id: SharedString::new(name),
        label: SharedString::new(name),
        detail: detail.into(),
    };
    let wanted = typed.to_lowercase();
    let known = nets.nets.iter().map(|net| net.name.trim_start_matches('/'));
    // Nets without a name of their own are called after one of their pins.
    let known = known.filter(|name| !name.is_empty() && !name.contains("-("));
    let known = known.filter(|name| *name != typed && name.to_lowercase().contains(&wanted));
    let is_known = nets
        .nets
        .iter()
        .any(|net| net.name.trim_start_matches('/') == typed);
    let detail = if is_known {
        "A net of this design"
    } else {
        "A new net name"
    };
    (!typed.is_empty())
        .then(|| choice(typed, detail))
        .into_iter()
        .chain(known.map(|name| choice(name, "A net of this design")))
        .collect()
}

/// The reply to `board_update_from_schematic`.
#[derive(Deserialize)]
struct BoardUpdate {
    output: Vec<BoardUpdateOutput>,
}

#[derive(Deserialize)]
struct BoardUpdateOutput {
    report: Vec<BoardUpdateRow>,
}

#[derive(Deserialize)]
struct BoardUpdateRow {
    kind: String,
    message: String,
    severity: String,
}

impl BoardUpdate {
    fn rows(&self) -> impl Iterator<Item = &BoardUpdateRow> {
        self.output.iter().flat_map(|output| &output.report)
    }

    fn added(&self) -> usize {
        self.rows()
            .filter(|row| row.kind == "add_footprint" && row.severity == "action")
            .count()
    }

    fn summary(&self) -> String {
        let mut summary = match self.added() {
            0 => "The board is up to date with the parts of the schematic.".to_owned(),
            1 => "Added 1 part to the board.".to_owned(),
            count => format!("Added {count} parts to the board."),
        };
        let problems = self
            .rows()
            .filter(|row| matches!(row.severity.as_str(), "error" | "warning"));
        for problem in problems {
            summary.push(' ');
            summary.push_str(&problem.message);
        }
        summary
    }
}

impl DesignCanvas {
    pub(super) fn start_tool(&mut self, kind: ToolKind, cx: &mut Context<Self>) {
        if kind.is_for_board() != self.is_board(cx) || self.drag.is_some() {
            return;
        }
        self.select(Vec::new(), false, cx);
        self.tool = Some(ActiveTool {
            kind,
            pointer: self.pointer_on_grid(cx),
            previewed_at: None,
            _preview: Task::ready(()),
        });
        self.refresh_preview(cx);
        cx.notify();
    }

    pub(super) fn end_tool(&mut self, cx: &mut Context<Self>) {
        self.tool = None;
        self.highlight = None;
        self.highlight_offset = [0.; 2];
        cx.notify();
    }

    fn pointer_on_grid(&self, cx: &App) -> Option<[f32; 2]> {
        let position = self.position_of(self.pointer?)?;
        let kind = self.tool.as_ref().map(|tool| &tool.kind);
        if matches!(kind, Some(ToolKind::Route(_))) {
            return Some(position);
        }
        Some(snapped(position, self.grid(cx)))
    }

    /// Adds the file to a command, which a schematic with several sheets needs.
    fn on_this_sheet(&self, mut arguments: Value, cx: &App) -> Value {
        if !self.is_board(cx)
            && let Some(document) = self.design.read(cx).document(cx)
        {
            arguments["document"] = json!(document.path);
        }
        arguments
    }

    /// Asks the engine to draw what a click would add.
    pub(super) fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let session = self.session(cx);
        let Some(tool) = &self.tool else {
            return;
        };
        match tool.kind {
            ToolKind::Route(_) => return self.move_route(cx),
            ToolKind::Area { .. } => return self.preview_area(),
            _ => {}
        }
        let (Some(session), Some(pointer)) = (session, tool.pointer) else {
            return;
        };
        let Some((command, arguments)) = tool.kind.command(pointer) else {
            self.highlight = None;
            return;
        };
        let is_placing = matches!(tool.kind, ToolKind::Place(_));
        let arguments = self.on_this_sheet(arguments, cx);
        let drawn = session.update(cx, |session, cx| {
            let read = |scene: &[u8]| Ok(Self::read_scene(scene)?.into_highlight());
            session.preview(command, arguments, read, cx)
        });
        let preview = cx.spawn(async move |this, cx| {
            let drawn = drawn.await;
            let shown = this.update(cx, |this, cx| {
                let Some(tool) = &mut this.tool else {
                    return;
                };
                match drawn {
                    Ok(drawn) => {
                        this.highlight = Some(Arc::new(drawn));
                        tool.previewed_at = Some(pointer);
                        this.follow_pointer();
                    }
                    Err(error) if is_placing => {
                        this.end_tool(cx);
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                    }
                    Err(error) => {
                        log::debug!("there is no preview here: {error:#}");
                        this.highlight = None;
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before the preview: {error}");
            }
        });
        if let Some(tool) = &mut self.tool {
            tool._preview = preview;
        }
    }

    /// Moves the preview of an item to the pointer. Lines change their shape
    /// instead, and are drawn again.
    fn follow_pointer(&mut self) {
        let Some(tool) = &self.tool else {
            return;
        };
        self.highlight_offset = match (&tool.kind, tool.pointer, tool.previewed_at) {
            (ToolKind::Place(_), Some(pointer), Some(at)) => {
                [pointer[0] - at[0], pointer[1] - at[1]]
            }
            _ => [0.; 2],
        };
    }

    pub(super) fn move_tool(&mut self, cx: &mut Context<Self>) {
        let pointer = self.pointer_on_grid(cx);
        let Some(tool) = self.tool.as_mut().filter(|tool| tool.pointer != pointer) else {
            return;
        };
        tool.pointer = pointer;
        if matches!(tool.kind, ToolKind::Place(_)) && tool.previewed_at.is_some() {
            self.follow_pointer();
        } else {
            self.refresh_preview(cx);
        }
        cx.notify();
    }

    pub(super) fn turn_tool(&mut self, edit: Edit, cx: &mut Context<Self>) {
        if let Some(tool) = &mut self.tool
            && let ToolKind::Place(placement) = &mut tool.kind
        {
            placement.turn(edit);
            self.refresh_preview(cx);
        } else if edit == Edit::Delete {
            self.take_back_corner(cx);
        }
    }

    pub(super) fn click_tool(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.pointer = Some(position);
        self.move_tool(cx);
        let Some(tool) = &mut self.tool else {
            return;
        };
        let Some(pointer) = tool.pointer else {
            return;
        };
        match &mut tool.kind {
            ToolKind::Place(placement) => {
                let (command, arguments) = placement.command(pointer);
                let is_label = matches!(placement.item, PlacedItem::Label(_));
                let arguments = self.on_this_sheet(arguments, cx);
                if is_label {
                    self.end_tool(cx);
                }
                self.change(command, arguments, cx);
            }
            ToolKind::Wire(points) => {
                let is_start = points.is_empty();
                let is_repeated = points.last() == Some(&pointer);
                extend_wire(points, pointer);
                let is_connected = self.drawing.as_ref().is_some_and(|drawing| {
                    !drawing.sheet_items_at(pointer, CONNECTION_REACH).is_empty()
                });
                if !is_start && (is_repeated || is_connected) {
                    self.finish_wire(cx);
                }
            }
            ToolKind::Route(_) => self.click_route(pointer, cx),
            ToolKind::Area { .. } => self.click_area(pointer, cx),
            ToolKind::Outline(start @ None) => *start = Some(pointer),
            ToolKind::Outline(Some(_)) => {
                if let Some((command, arguments)) = tool.kind.command(pointer) {
                    self.end_tool(cx);
                    self.change(command, arguments, cx);
                }
            }
        }
        cx.notify();
    }

    /// Undoes the last click of a route or of a copper area.
    fn take_back_corner(&mut self, cx: &mut Context<Self>) {
        match self.tool.as_mut().map(|tool| &mut tool.kind) {
            Some(ToolKind::Route(route)) if route.is_started => {
                self.step_route("route_undo_segment", json!({}), cx)
            }
            Some(ToolKind::Area { corners, .. }) => {
                corners.pop();
                self.preview_area();
                cx.notify();
            }
            _ => {}
        }
    }

    fn finish_line(&mut self, cx: &mut Context<Self>) {
        match self.tool.as_ref().map(|tool| &tool.kind) {
            Some(ToolKind::Route(route)) if route.is_started => {
                self.step_route("route_finish", json!({}), cx)
            }
            Some(ToolKind::Area { .. }) => self.finish_area(cx),
            _ => self.finish_wire(cx),
        }
    }

    /// Ends the tool with whatever it has begun.
    pub(super) fn close_tool(&mut self, cx: &mut Context<Self>) {
        if let Some(ActiveTool {
            kind: ToolKind::Route(route),
            ..
        }) = &self.tool
            && route.is_started
        {
            self.step_route("route_cancel", json!({}), cx);
        }
        self.end_tool(cx);
    }

    fn finish_wire(&mut self, cx: &mut Context<Self>) {
        let Some(tool) = &mut self.tool else {
            return;
        };
        let ToolKind::Wire(points) = &mut tool.kind else {
            return;
        };
        let points = std::mem::take(points);
        if points.len() > 1 {
            let (command, arguments) = wire_command(&points);
            let arguments = self.on_this_sheet(arguments, cx);
            self.change(command, arguments, cx);
        }
        cx.notify();
    }

    /// Drops an unfinished line first, and the tool when there is none.
    pub(super) fn cancel_tool(&mut self, cx: &mut Context<Self>) {
        let Some(tool) = &mut self.tool else {
            return;
        };
        match &mut tool.kind {
            ToolKind::Wire(points) if !points.is_empty() => {
                points.clear();
                self.highlight = None;
                cx.notify();
            }
            ToolKind::Outline(start @ Some(_)) => {
                *start = None;
                self.highlight = None;
                cx.notify();
            }
            ToolKind::Route(route) if route.is_started => {
                self.step_route("route_cancel", json!({}), cx)
            }
            ToolKind::Area { corners, .. } if !corners.is_empty() => {
                corners.clear();
                self.preview_area();
                cx.notify();
            }
            _ => self.end_tool(cx),
        }
    }

    pub(super) fn hint(&self, cx: &App) -> Option<&'static str> {
        if self.routing.is_autorouting() {
            return Some("Autorouting. A large board can take two minutes.");
        }
        if let Some(tool) = &self.tool {
            return Some(tool.kind.hint());
        }
        if let Some(heat) = &self.heat {
            return heat.hint();
        }
        let is_empty = self.design.read(cx).document(cx)?.item_count == 0;
        (is_empty && self.search.is_none()).then(|| {
            if self.is_board(cx) {
                "Choose Update from Schematic to bring in the parts."
            } else {
                "Choose Place Symbol to start the schematic."
            }
        })
    }

    pub(super) fn open_search(
        &mut self,
        placeholder: &'static str,
        search: impl Fn(
            &EngineSession,
            String,
            &mut Context<EngineSession>,
        ) -> Task<Result<Vec<SearchChoice>>>
        + 'static,
        choose: impl Fn(&mut Self, SearchChoice, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let this = cx.weak_entity();
        let picker = search_picker(
            placeholder,
            move |text, cx| session.update(cx, |session, cx| search(session, text, cx)),
            move |choice, _, cx| {
                if let Err(error) = this.update(cx, |this, cx| choose(this, choice, cx)) {
                    log::debug!("the design closed before the choice: {error}");
                }
            },
            window,
            cx,
        );
        window.focus(&picker.focus_handle(cx), cx);
        let dismissed =
            cx.subscribe_in(&picker, window, |this, _, _: &DismissEvent, window, cx| {
                this.search = None;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            });
        self.search = Some((picker, dismissed));
        cx.notify();
    }

    fn search_library(
        &mut self,
        placeholder: &'static str,
        kind: &'static str,
        library: Option<&'static str>,
        item: fn(SharedString) -> PlacedItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_search(
            placeholder,
            move |session, text, cx| {
                let mut arguments = json!({ "kind": kind, "text": text, "limit": SEARCH_LIMIT });
                if let Some(library) = library {
                    arguments["library"] = json!(library);
                }
                let found = session.query_as::<LibraryHits>("library_search", arguments, cx);
                cx.background_spawn(async move {
                    Ok(found.await?.hits.into_iter().map(Into::into).collect())
                })
            },
            move |this, choice, cx| {
                this.start_tool(ToolKind::Place(Placement::new(item(choice.id))), cx)
            },
            window,
            cx,
        );
    }

    pub(super) fn place_part(
        &mut self,
        _: &PlacePart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_board(cx) {
            let item = PlacedItem::Footprint;
            self.search_library("Search footprints…", "footprint", None, item, window, cx);
        } else {
            let item = PlacedItem::Symbol;
            self.search_library("Search symbols…", "symbol", None, item, window, cx);
        }
    }

    fn place_power(&mut self, _: &PlacePower, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_board(cx) {
            let library = Some(POWER_LIBRARY);
            let item = PlacedItem::Symbol;
            self.search_library("Search power symbols…", "symbol", library, item, window, cx);
        }
    }

    pub(super) fn place_label(
        &mut self,
        _: &PlaceLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_board(cx) {
            return;
        }
        self.open_search(
            "Name of the net…",
            |session, text, cx| {
                let nets = session.query_as::<NetNames>("schematic_net_navigator", json!({}), cx);
                cx.background_spawn(async move { Ok(label_choices(&text, nets.await?)) })
            },
            |this, choice, cx| {
                let placement = Placement::new(PlacedItem::Label(choice.id));
                this.start_tool(ToolKind::Place(placement), cx)
            },
            window,
            cx,
        );
    }

    /// The reference of the selected symbol, if it can have a footprint.
    pub(super) fn selected_part(&self, cx: &App) -> Option<SharedString> {
        let inspector = self.inspector.as_ref()?.as_ref().ok()?;
        inspector.read(cx).part_reference()
    }

    pub(super) fn choose_footprint(
        &mut self,
        _: &ChooseFootprint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(reference) = self.selected_part(cx) else {
            return;
        };
        let assigned = reference.clone();
        self.open_search(
            "Search footprints that fit this symbol…",
            move |session, text, cx| {
                let arguments = json!({
                    "reference": reference,
                    "by_footprint_filters": true,
                    "by_pin_count": true,
                    "text": text,
                    "limit": SEARCH_LIMIT,
                });
                let found =
                    session.query_as::<FootprintCandidates>("footprint_candidates", arguments, cx);
                cx.background_spawn(async move {
                    Ok(found
                        .await?
                        .footprints
                        .into_iter()
                        .map(Into::into)
                        .collect())
                })
            },
            move |this, choice, cx| {
                let assignment = json!({ "reference": assigned, "footprint": choice.id });
                let arguments = json!({ "assignments": [assignment] });
                this.change("symbol_assign_footprints", arguments, cx);
            },
            window,
            cx,
        );
    }

    pub(super) fn update_from_schematic(
        &mut self,
        _: &UpdateFromSchematic,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_board(cx) {
            return;
        }
        let updated = self.design.update(cx, |design, cx| {
            design.change("board_update_from_schematic", json!({}), cx)
        });
        cx.spawn(async move |this, cx| {
            let Some(reply) = updated.await else {
                return;
            };
            let shown = this.update(cx, |this, cx| {
                let update = match serde_json::from_value::<BoardUpdate>(reply) {
                    Ok(update) => update,
                    Err(error) => {
                        log::error!("could not read the report of the update: {error}");
                        return;
                    }
                };
                if update.added() > 0 {
                    // New parts are put beside the board, which can be out of view.
                    this.viewport = None;
                    this.fits_content = true;
                }
                this.design
                    .update(cx, |design, cx| design.show_notice(update.summary(), cx));
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its update ended: {error}");
            }
        })
        .detach();
    }

    /// Whether other files can be made from the file of the design. A person is
    /// told to save it first.
    pub(super) fn is_saved(&mut self, cx: &mut Context<Self>) -> bool {
        let is_dirty = self.design.read(cx).is_dirty(cx);
        if is_dirty {
            self.design.update(cx, |design, cx| {
                design.show_notice(
                    "Save the design first. Files are made from what is saved.",
                    cx,
                )
            });
        }
        !is_dirty
    }

    /// Asks for a STEP file to write the solid model of the board to.
    pub(super) fn export_step(&mut self, _: &ExportBoard, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_board(cx) || self.is_building_model || !self.is_saved(cx) {
            return;
        }
        let board = self.design.read(cx).abs_path().clone();
        let suggested = board.with_extension("step");
        let name = suggested.file_name().unwrap_or_default().to_string_lossy();
        let folder = board.parent().unwrap_or(&board);
        let chosen = cx.prompt_for_new_path(folder, Some(&name));
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let exported = async {
                let Some(file) = chosen.await?? else {
                    return Ok(None);
                };
                this.update(cx, |this, cx| {
                    this.is_building_model = true;
                    let notice = "Building the STEP file. A board with many parts can take a \
                                  minute.";
                    this.design
                        .update(cx, |design, cx| design.show_notice(notice, cx));
                    cx.notify();
                })?;
                let written = cx.background_spawn({
                    let file = file.clone();
                    async move { export_board(&board, &file, &executor).await }
                });
                let warning = written.await?.map(|warning| format!(" {warning}"));
                let done = format!("Exported to {}.", file.display());
                anyhow::Ok(Some(done + &warning.unwrap_or_default()))
            }
            .await;
            let shown = this.update(cx, |this, cx| {
                this.is_building_model = false;
                this.design.update(cx, |design, cx| match exported {
                    Ok(Some(notice)) => design.show_notice(notice, cx),
                    Ok(None) => {}
                    Err(error) => design.show_error(&error, cx),
                });
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its export ended: {error}");
            }
        })
        .detach();
    }

    /// Shows the board in a solid design that stays linked to its file. The
    /// design is created beside the board the first time.
    pub(super) fn open_in_3d(&mut self, _: &OpenIn3D, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_board(cx) || self.is_building_model {
            return;
        }
        if !self.is_saved(cx) {
            return;
        }
        let board = self.design.read(cx).abs_path().clone();
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let workspace = workspace.downgrade();
        let name = board.file_stem().unwrap_or_default().to_string_lossy();
        let file = board.with_file_name(format!("{name}-3d.sc"));
        let is_new = !file.exists();
        if is_new {
            self.design.update(cx, |design, cx| {
                design.show_notice(
                    "Building the 3D model. A board with many parts can take a minute.",
                    cx,
                )
            });
        }
        self.is_building_model = true;
        cx.notify();
        let executor = cx.background_executor().clone();
        let built = cx.background_spawn({
            let file = file.clone();
            async move {
                if is_new {
                    create_board_model(&board, &file, &executor).await
                } else {
                    Ok(None)
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let opened = async {
                let warning = built.await?;
                let shown = file.file_name().unwrap_or_default().to_string_lossy();
                let shown = format!(
                    "The 3D model is in {shown}. After you save changes here, choose Update Links \
                     there."
                );
                open_files(
                    &workspace,
                    WorkbenchKind::MechanicalCad,
                    vec![file.clone()],
                    cx,
                )
                .await?;
                let warning = warning.map(|warning| format!(" {warning}"));
                anyhow::Ok(is_new.then(|| shown + &warning.unwrap_or_default()))
            }
            .await;
            let shown = this.update(cx, |this, cx| {
                this.is_building_model = false;
                this.design.update(cx, |design, cx| match opened {
                    Ok(Some(notice)) => design.show_notice(notice, cx),
                    Ok(None) => {}
                    Err(error) => design.show_error(&error, cx),
                });
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its model was built: {error}");
            }
        })
        .detach();
    }

    pub(super) fn authoring_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        view.on_action(window.listener_for(canvas, Self::place_part))
            .on_action(window.listener_for(canvas, Self::place_power))
            .on_action(window.listener_for(canvas, Self::place_label))
            .on_action(window.listener_for(canvas, Self::choose_footprint))
            .on_action(window.listener_for(canvas, Self::update_from_schematic))
            .on_action(window.listener_for(canvas, Self::open_in_3d))
            .on_action(window.listener_for(canvas, Self::export_step))
            .on_action(window.listener_for(canvas, |this, _: &DrawWire, _, cx| {
                let kind = if this.is_board(cx) {
                    ToolKind::Route(Route::default())
                } else {
                    ToolKind::Wire(Vec::new())
                };
                this.start_tool(kind, cx)
            }))
            .on_action(
                window.listener_for(canvas, |this, _: &PlaceNoConnect, _, cx| {
                    let placement = Placement::new(PlacedItem::NoConnect);
                    this.start_tool(ToolKind::Place(placement), cx)
                }),
            )
            .on_action(window.listener_for(canvas, |this, _: &DrawOutline, _, cx| {
                this.start_tool(ToolKind::Outline(None), cx)
            }))
            .on_action(
                window.listener_for(canvas, |this, _: &menu::Confirm, _, cx| {
                    this.finish_line(cx)
                }),
            )
    }

    pub(super) fn authoring_tools(&self, cx: &App) -> Vec<Tool> {
        let kind = self.tool.as_ref().map(|tool| &tool.kind);
        let placed = kind.and_then(|kind| match kind {
            ToolKind::Place(placement) => Some(&placement.item),
            _ => None,
        });
        let buttons = if self.is_board(cx) {
            vec![
                ToolButton::new(
                    "update-from-schematic",
                    IconName::Download,
                    "Update from Schematic",
                    UpdateFromSchematic,
                ),
                ToolButton::new(
                    "place-part",
                    IconName::Footprint,
                    "Place Footprint",
                    PlacePart,
                )
                .active(matches!(placed, Some(PlacedItem::Footprint(_)))),
                ToolButton::new(
                    "draw-outline",
                    IconName::Rectangle,
                    "Board Outline",
                    DrawOutline,
                )
                .active(matches!(kind, Some(ToolKind::Outline(_)))),
                ToolButton::new("open-in-3d", IconName::Box, "Open in 3D", OpenIn3D)
                    .unavailable(self.is_building_model.then_some("The model is being built")),
                ToolButton::new(
                    "export-step",
                    IconName::Download,
                    "Export STEP",
                    ExportBoard,
                )
                .unavailable(self.is_building_model.then_some("The model is being built")),
            ]
        } else {
            vec![
                ToolButton::new("place-part", IconName::Part, "Place Symbol", PlacePart)
                    .active(matches!(placed, Some(PlacedItem::Symbol(_)))),
                ToolButton::new(
                    "place-power",
                    IconName::PowerSymbol,
                    "Place Power Symbol",
                    PlacePower,
                ),
                ToolButton::new("draw-wire", IconName::Wire, "Wire", DrawWire)
                    .active(matches!(kind, Some(ToolKind::Wire(_)))),
                ToolButton::new("place-label", IconName::NetLabel, "Net Label", PlaceLabel)
                    .active(matches!(placed, Some(PlacedItem::Label(_)))),
                ToolButton::new(
                    "place-no-connect",
                    IconName::Close,
                    "No Connection",
                    PlaceNoConnect,
                )
                .active(matches!(placed, Some(PlacedItem::NoConnect))),
                ToolButton::new(
                    "choose-footprint",
                    IconName::Footprint,
                    "Choose Footprint",
                    ChooseFootprint,
                )
                .unavailable(
                    self.selected_part(cx)
                        .is_none()
                        .then_some("Select a symbol first"),
                ),
            ]
        };
        let tools = buttons.into_iter().map(Tool::Button);
        tools.chain([Tool::Separator]).collect()
    }
}

/// The open search and what closes it.
pub(super) type OpenSearch = (Entity<SearchPicker>, Subscription);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wires_turn_once_between_clicks() {
        let mut points = Vec::new();
        extend_wire(&mut points, [0., 0.]);
        extend_wire(&mut points, [10., 5.]);
        extend_wire(&mut points, [10., 9.]);
        extend_wire(&mut points, [12., 20.]);
        assert_eq!(
            points,
            [
                [0., 0.],
                [10., 0.],
                [10., 5.],
                [10., 9.],
                [10., 20.],
                [12., 20.]
            ]
        );
        extend_wire(&mut points, [12., 20.]);
        assert_eq!(points.len(), 6);
    }

    #[test]
    fn test_placed_items_turn_before_they_are_placed() {
        let mut symbol = Placement::new(PlacedItem::Symbol("Device:R".into()));
        symbol.turn(Edit::Rotate { clockwise: true });
        symbol.turn(Edit::Mirror {
            left_to_right: true,
        });
        let (command, arguments) = symbol.command([1.27, 2.54]);
        assert_eq!(command, "symbol_place");
        assert_eq!(
            arguments,
            json!({ "lib_id": "Device:R", "at": [1_270_000, 2_540_000], "angle": 270, "mirror": "y" })
        );
        symbol.turn(Edit::Mirror {
            left_to_right: false,
        });
        assert_eq!((symbol.quarter_turns, symbol.mirror), (1, None));
    }

    #[test]
    fn test_labels_offer_the_typed_name_and_known_nets() {
        let names = ["/LED_A", "GND", "Net-(D1-K)"].map(|name| NetName { name: name.into() });
        let nets = || NetNames {
            nets: names
                .iter()
                .map(|net| NetName {
                    name: net.name.clone(),
                })
                .collect(),
        };
        let ids = |typed: &str| -> Vec<_> {
            let choices = label_choices(typed, nets());
            choices.into_iter().map(|choice| choice.id).collect()
        };
        assert_eq!(ids(""), ["LED_A", "GND"]);
        assert_eq!(ids("led"), ["led", "LED_A"]);
        assert_eq!(ids("GND"), ["GND"]);
    }
}
