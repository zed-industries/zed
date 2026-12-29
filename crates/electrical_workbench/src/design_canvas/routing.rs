use engineering_workbench::{MenuChoice, SearchChoice};

use super::{authoring::ToolKind, editing::nanometres, *};
use crate::drawing::LayerRole;

/// How long the autorouter may take, in seconds. The engine answers nothing
/// else meanwhile.
const AUTOROUTE_LIMIT: u32 = 120;
const FRONT_COPPER: &str = "F.Cu";
/// How close to its first corner a click ends a copper area, in points.
const CLOSING_REACH: f32 = 8.;
const CONNECTION_COLOR: [f32; 4] = [1., 1., 1., 0.9];
/// For a track that breaks a rule. No copper layer has this color.
const COLLISION_COLOR: [f32; 4] = [0.2, 1., 0.3, 1.];
/// Dims a track that the router is moving away.
const REPLACED_COLOR: [f32; 4] = [0., 0., 0., 0.7];

actions!(
    electrical_workbench,
    [
        /// Places a via at the end of the track that is being routed, and goes on
        /// on the other side. Between routes, changes the copper layer.
        PlaceVia,
        /// Bends the track that is being routed the other way.
        FlipCorner,
        /// Draws a copper area for a net, such as a ground plane.
        DrawCopperArea,
        /// Fills all copper areas again, around the tracks as they are now.
        FillCopperAreas,
        /// Routes all open connections of the board.
        Autoroute,
        /// Routes the open connections of the selected items.
        AutorouteSelection,
        /// Removes the tracks that connect the selected items.
        RemoveRoutes,
    ]
);

/// The route that a tool is drawing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in crate::design_canvas) struct Route {
    pub(super) is_started: bool,
    /// Whether the engine is moving the end of the route.
    is_moving: bool,
    /// How many clicks the engine has not answered yet.
    pending_clicks: usize,
    /// Whether the mouse went on meanwhile.
    is_late: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Obstacles {
    #[default]
    GoAround,
    PushAside,
}

#[derive(Clone, Debug, Deserialize)]
struct BoardLayer {
    name: SharedString,
    #[serde(default)]
    user_name: SharedString,
    copper: bool,
}

/// The reply to Kelvin's `layers` command.
#[derive(Deserialize)]
struct BoardLayers {
    layers: Vec<BoardLayer>,
}

/// The reply to Kelvin's `board_ratsnest` command.
#[derive(Deserialize)]
struct Ratsnest {
    edges: Vec<Connection>,
}

#[derive(Deserialize)]
struct Connection {
    source: ConnectionEnd,
    target: ConnectionEnd,
}

#[derive(Deserialize)]
struct ConnectionEnd {
    at: [f64; 2],
}

/// The reply to the commands that start, fix, and end a route.
#[derive(Deserialize)]
struct RouteStep {
    routing: bool,
    layer: SharedString,
    nets: Vec<i64>,
}

/// The reply to Kelvin's `board_autoroute` command. A board with copper areas
/// also gets a report on how they were filled again.
#[derive(Deserialize)]
struct Autorouted {
    output: Vec<Value>,
}

impl Autorouted {
    fn summary(self) -> Option<String> {
        let mut reports = self.output.into_iter();
        let report = reports.find_map(|report| {
            let report = serde_json::from_value::<AutorouteReport>(report);
            report.ok()
        });
        Some(report?.summary())
    }
}

#[derive(Deserialize)]
struct AutorouteReport {
    connections: usize,
    routed: usize,
    stopped: Option<Value>,
}

impl AutorouteReport {
    fn summary(&self) -> String {
        let Self {
            connections,
            routed,
            stopped,
        } = self;
        let open = connections.saturating_sub(*routed);
        match (connections, open) {
            (0, _) => "There is nothing left to route.".to_owned(),
            (1, 0) => "Routed the open connection.".to_owned(),
            (_, 0) => format!("Routed all {connections} connections."),
            _ if stopped.is_some() => format!(
                "Routed {routed} of {connections} connections before the time ran out. Autoroute \
                 again to go on."
            ),
            _ => format!(
                "Routed {routed} of {connections} connections. The rest did not fit: move parts \
                 apart, or route them by hand."
            ),
        }
    }
}

/// The reply to Kelvin's `nets` command.
#[derive(Deserialize)]
struct BoardNets {
    nets: Vec<BoardNet>,
}

#[derive(Deserialize)]
struct BoardNet {
    name: String,
    pads: usize,
}

/// The nets that a copper area can have, those with the most pads first.
fn net_choices(typed: &str, nets: BoardNets) -> Vec<SearchChoice> {
    let typed = typed.trim().to_lowercase();
    let mut nets = nets.nets;
    nets.retain(|net| {
        net.pads > 1 && !net.name.is_empty() && net.name.to_lowercase().contains(&typed)
    });
    nets.sort_by_key(|net| std::cmp::Reverse(net.pads));
    let choices = nets.into_iter().map(|net| SearchChoice {
        id: SharedString::new(&*net.name),
        label: net.name.trim_start_matches('/').to_owned().into(),
        detail: format!("{} pads", net.pads).into(),
    });
    choices.collect()
}

pub(super) struct Routing {
    copper_layers: Vec<BoardLayer>,
    layer: SharedString,
    obstacles: Obstacles,
    /// Straight lines between what still has to be connected.
    pub(super) connections: Option<Arc<Drawing>>,
    open_connections: Option<usize>,
    hides_connections: bool,
    is_autorouting: bool,
    _load: Task<()>,
}

impl Routing {
    pub(super) fn new() -> Self {
        Self {
            copper_layers: Vec::new(),
            layer: FRONT_COPPER.into(),
            obstacles: Obstacles::default(),
            connections: None,
            open_connections: None,
            hides_connections: false,
            is_autorouting: false,
            _load: Task::ready(()),
        }
    }

    pub(super) fn is_autorouting(&self) -> bool {
        self.is_autorouting
    }

    #[cfg(test)]
    pub(super) fn open_connections(&self) -> Option<usize> {
        self.open_connections
    }
}

impl DesignCanvas {
    /// Reads what a board has beside its drawing: its copper layers and the
    /// connections that are open.
    pub(super) fn load_connections(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx).filter(|_| self.is_board(cx)) else {
            return;
        };
        let (layers, ratsnest) = session.update(cx, |session, cx| {
            (
                session.query_as::<BoardLayers>("layers", json!({}), cx),
                session.query_as::<Ratsnest>("board_ratsnest", json!({}), cx),
            )
        });
        self.routing._load = cx.spawn(async move |this, cx| {
            let loaded = futures::future::try_join(layers, ratsnest).await;
            let shown = this.update(cx, |this, cx| {
                let (layers, ratsnest) = match loaded {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        log::error!("could not read the open connections: {error:#}");
                        return;
                    }
                };
                let routing = &mut this.routing;
                routing.copper_layers = layers.layers;
                routing.copper_layers.retain(|layer| layer.copper);
                routing.open_connections = Some(ratsnest.edges.len());
                let millimetres = |end: &ConnectionEnd| end.at.map(|side| side as f32 / NANOMETRES);
                let lines = ratsnest
                    .edges
                    .iter()
                    .map(|edge| [millimetres(&edge.source), millimetres(&edge.target)]);
                let lines = Drawing::of_lines(lines, CONNECTION_COLOR);
                routing.connections = Some(Arc::new(lines));
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its connections were read: {error}");
            }
        });
    }

    pub(super) fn shown_connections(&self) -> Option<Arc<Drawing>> {
        let connections = self.routing.connections.clone();
        connections.filter(|_| !self.routing.hides_connections)
    }

    fn copper_color(&self, name: &str) -> [f32; 4] {
        let known = self.board_layers();
        let known = known.iter().find(|(layer, _)| layer == name);
        let known = known.map(|(_, color)| *color);
        known
            .or_else(|| usual_copper_color(name))
            .unwrap_or([1.; 4])
    }

    fn set_copper_layer(&mut self, layer: SharedString, cx: &mut Context<Self>) {
        let is_routing = matches!(
            self.tool_kind(),
            Some(ToolKind::Route(Route {
                is_started: true,
                ..
            }))
        );
        if is_routing {
            self.step_route("route_switch_layer", json!({ "layer": layer }), cx);
        } else {
            self.routing.layer = layer;
        }
        cx.notify();
    }

    fn tool_kind(&self) -> Option<&ToolKind> {
        self.tool.as_ref().map(|tool| &tool.kind)
    }

    fn route_mut(&mut self) -> Option<&mut Route> {
        match self.tool.as_mut().map(|tool| &mut tool.kind) {
            Some(ToolKind::Route(route)) => Some(route),
            _ => None,
        }
    }

    /// Lets the end of the route follow the mouse. Places that the mouse
    /// passes while the engine is busy are left out.
    pub(super) fn move_route(&mut self, cx: &mut Context<Self>) {
        let pointer = self.tool.as_ref().and_then(|tool| tool.pointer);
        let (Some(session), Some(pointer)) = (self.session(cx), pointer) else {
            return;
        };
        let Some(route) = self.route_mut() else {
            return;
        };
        if !route.is_started {
            return;
        }
        if route.is_moving || route.pending_clicks > 0 {
            route.is_late = true;
            return;
        }
        route.is_moving = true;
        let arguments = json!({ "view": "route", "to": nanometres(pointer) });
        let drawn = session.update(cx, |session, cx| {
            session.scene(arguments, Self::read_scene, cx)
        });
        cx.spawn(async move |this, cx| {
            let drawn = drawn.await;
            let shown = this.update(cx, |this, cx| {
                let Some(route) = this.route_mut() else {
                    return;
                };
                route.is_moving = false;
                let is_late = std::mem::take(&mut route.is_late);
                if !route.is_started {
                    return;
                }
                match drawn {
                    Ok(drawn) => this.show_route(drawn),
                    Err(error) => log::error!("could not draw the route: {error:#}"),
                }
                if is_late {
                    this.move_route(cx);
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed while routing: {error}");
            }
        })
        .detach();
    }

    fn show_route(&mut self, mut drawing: Drawing) {
        for layer in &mut drawing.layers {
            layer.color = match layer.role {
                LayerRole::Collision => COLLISION_COLOR,
                LayerRole::Replaced => REPLACED_COLOR,
                _ => {
                    let color = self.copper_color(layer.name.as_deref().unwrap_or_default());
                    color.map(|channel| channel + (1. - channel) * 0.35)
                }
            };
        }
        self.highlight = Some(Arc::new(drawing));
        self.highlight_offset = [0.; 2];
    }

    pub(super) fn click_route(&mut self, pointer: [f32; 2], cx: &mut Context<Self>) {
        let Some(route) = self.route_mut() else {
            return;
        };
        let at = nanometres(pointer);
        if route.is_started {
            route.pending_clicks += 1;
            // The router fixes the track as it was last drawn, which can be
            // short of a quick click.
            self.change("route_move", json!({ "at": at }), cx);
            self.step_route("route_fix", json!({ "at": at }), cx);
            return;
        }
        let mode = match self.routing.obstacles {
            Obstacles::GoAround => "walkaround",
            Obstacles::PushAside => "shove",
        };
        let arguments = json!({ "at": at, "layer": self.routing.layer, "mode": mode });
        self.step_route("route_start", arguments, cx);
    }

    /// Runs a command of the router and takes over what it says about the
    /// route.
    pub(super) fn step_route(
        &mut self,
        command: &'static str,
        arguments: Value,
        cx: &mut Context<Self>,
    ) {
        let stepped = self
            .design
            .update(cx, |design, cx| design.change(command, arguments, cx));
        cx.spawn(async move |this, cx| {
            let reply = stepped.await;
            let shown = this.update(cx, |this, cx| {
                if command == "route_fix"
                    && let Some(route) = this.route_mut()
                {
                    route.pending_clicks = route.pending_clicks.saturating_sub(1);
                }
                let Some(reply) = reply else {
                    this.move_route(cx);
                    return;
                };
                match serde_json::from_value::<RouteStep>(reply) {
                    Ok(step) => this.route_stepped(command, step, cx),
                    Err(error) => log::error!("could not read the state of the route: {error}"),
                }
            });
            if let Err(error) = shown {
                log::debug!("the board closed while routing: {error}");
            }
        })
        .detach();
    }

    fn route_stepped(&mut self, command: &str, step: RouteStep, cx: &mut Context<Self>) {
        let layer = self.routing.copper_layers.iter().find(|layer| {
            // The router names a layer as the board file does, which can have
            // names of its own.
            layer.user_name == step.layer || layer.name == step.layer
        });
        if let Some(layer) = layer {
            self.routing.layer = layer.name.clone();
        }
        let is_loose = command == "route_start" && step.nets.is_empty();
        let Some(route) = self.route_mut() else {
            if step.routing {
                // The tool was closed before the route began.
                self.step_route("route_cancel", json!({}), cx);
            }
            return;
        };
        route.is_started = step.routing && !is_loose;
        if is_loose {
            self.step_route("route_cancel", json!({}), cx);
            self.design.update(cx, |design, cx| {
                design.show_notice("Start on a pad, a via, or a track that has a net.", cx)
            });
        }
        if step.routing && !is_loose {
            self.move_route(cx);
        } else {
            self.highlight = None;
        }
        cx.notify();
    }

    fn place_via(&mut self, _: &PlaceVia, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_board(cx) {
            return;
        }
        if self.route_mut().is_some_and(|route| route.is_started) {
            self.step_route("route_place_via", json!({}), cx);
            return;
        }
        let layers = &self.routing.copper_layers;
        let current = layers.iter().position(|it| it.name == self.routing.layer);
        let next = current.map_or(0, |index| (index + 1) % layers.len().max(1));
        if let Some(next) = layers.get(next).map(|layer| layer.name.clone()) {
            self.set_copper_layer(next, cx);
        }
    }

    fn flip_corner(&mut self, _: &FlipCorner, _: &mut Window, cx: &mut Context<Self>) {
        if self.route_mut().is_some_and(|route| route.is_started) {
            self.step_route("route_flip_posture", json!({}), cx);
        }
    }

    fn draw_copper_area(
        &mut self,
        _: &DrawCopperArea,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_board(cx) {
            return;
        }
        self.open_search(
            "Net of the copper area…",
            |session, text, cx| {
                let nets = session.query_as::<BoardNets>("nets", json!({}), cx);
                cx.background_spawn(async move { Ok(net_choices(&text, nets.await?)) })
            },
            |this, choice, cx| {
                let corners = Vec::new();
                this.start_tool(
                    ToolKind::Area {
                        net: choice.id,
                        corners,
                    },
                    cx,
                )
            },
            window,
            cx,
        );
    }

    /// Draws the outline of a copper area without the engine.
    pub(super) fn preview_area(&mut self) {
        let Some(tool) = &self.tool else {
            return;
        };
        let ToolKind::Area { corners, .. } = &tool.kind else {
            return;
        };
        let mut corners = corners.clone();
        corners.extend(tool.pointer);
        let closing = [corners.last().copied(), corners.first().copied()];
        let lines = corners.array_windows::<2>().copied();
        let lines = lines.chain(match closing {
            [Some(last), Some(first)] if corners.len() > 2 => Some([last, first]),
            _ => None,
        });
        let color = self.copper_color(&self.routing.layer);
        self.highlight = Some(Arc::new(Drawing::of_lines(lines, color)));
        self.highlight_offset = [0.; 2];
    }

    pub(super) fn click_area(&mut self, pointer: [f32; 2], cx: &mut Context<Self>) {
        let reach = self
            .viewport
            .map_or(0., |viewport| CLOSING_REACH / viewport.scale());
        let Some(ToolKind::Area { corners, .. }) = self.tool.as_mut().map(|tool| &mut tool.kind)
        else {
            return;
        };
        let is_near =
            |corner: &[f32; 2]| (corner[0] - pointer[0]).hypot(corner[1] - pointer[1]) <= reach;
        let is_closed = corners.len() > 2 && corners.first().is_some_and(is_near);
        let is_repeated = corners.last() == Some(&pointer);
        if is_closed || is_repeated {
            self.finish_area(cx);
        } else {
            corners.push(pointer);
            self.preview_area();
        }
    }

    pub(super) fn finish_area(&mut self, cx: &mut Context<Self>) {
        let Some(ToolKind::Area { net, corners }) = self.tool_kind() else {
            return;
        };
        if corners.len() < 3 {
            return;
        }
        let points: Vec<_> = corners.iter().copied().map(nanometres).collect();
        let area = json!({ "layer": self.routing.layer, "net": net, "points": points });
        self.end_tool(cx);
        self.change("board_add_zone", area, cx);
        self.change("zone_fill", json!({}), cx);
    }

    fn autoroute(&mut self, items: Option<Vec<SharedString>>, cx: &mut Context<Self>) {
        if !self.is_board(cx) || self.routing.is_autorouting {
            return;
        }
        if self.tool.is_some() {
            self.close_tool(cx);
        }
        let mut arguments = json!({ "max_seconds": AUTOROUTE_LIMIT });
        if let Some(items) = items {
            arguments["items"] = json!(items);
        }
        self.routing.is_autorouting = true;
        cx.notify();
        let routed = self.design.update(cx, |design, cx| {
            design.change("board_autoroute", arguments, cx)
        });
        cx.spawn(async move |this, cx| {
            let reply = routed.await;
            let shown = this.update(cx, |this, cx| {
                this.routing.is_autorouting = false;
                cx.notify();
                let Some(reply) = reply else {
                    return;
                };
                match serde_json::from_value::<Autorouted>(reply) {
                    Ok(routed) => {
                        let summary = routed.summary();
                        this.design.update(cx, |design, cx| {
                            match summary {
                                Some(summary) => design.show_notice(summary, cx),
                                None => log::error!("the autorouter did not report its work"),
                            }
                            // Tracks that the autorouter lays can break a rule.
                            cx.emit(DesignEvent::CheckNeeded);
                        });
                    }
                    Err(error) => log::error!("could not read the autoroute report: {error}"),
                }
            });
            if let Err(error) = shown {
                log::debug!("the board closed before it was routed: {error}");
            }
        })
        .detach();
    }

    pub(super) fn routing_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        view.on_action(window.listener_for(canvas, Self::place_via))
            .on_action(window.listener_for(canvas, Self::flip_corner))
            .on_action(window.listener_for(canvas, Self::draw_copper_area))
            .on_action(
                window.listener_for(canvas, |this, _: &FillCopperAreas, _, cx| {
                    if this.is_board(cx) {
                        this.change("zone_fill", json!({}), cx)
                    }
                }),
            )
            .on_action(window.listener_for(canvas, |this, _: &Autoroute, _, cx| {
                this.autoroute(None, cx)
            }))
            .on_action(
                window.listener_for(canvas, |this, _: &AutorouteSelection, _, cx| {
                    if !this.selection.is_empty() {
                        this.autoroute(Some(this.selection.clone()), cx)
                    }
                }),
            )
            .on_action(
                window.listener_for(canvas, |this, _: &RemoveRoutes, _, cx| {
                    if this.is_board(cx) && !this.selection.is_empty() {
                        let arguments = json!({ "ids": this.selection });
                        this.change("board_unroute_selected", arguments, cx)
                    }
                }),
            )
    }

    /// A menu choice that changes this canvas.
    pub(super) fn choice(
        label: impl Into<SharedString>,
        cx: &Context<Self>,
        choose: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> MenuChoice {
        let this = cx.weak_entity();
        MenuChoice::new(label, move |window, cx| {
            if let Err(error) = this.update(cx, |this, cx| choose(this, window, cx)) {
                log::debug!("the design closed before the choice: {error}");
            }
        })
    }

    pub(super) fn routing_tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let busy = self
            .routing
            .is_autorouting
            .then_some("Autoroute is at work");
        let unselected = self.selection.is_empty().then_some("Select an item first");
        let is_routing = matches!(self.tool_kind(), Some(ToolKind::Route(_)));
        let is_area = matches!(self.tool_kind(), Some(ToolKind::Area { .. }));
        let layers = self.routing.copper_layers.iter().map(|layer| {
            let name = layer.name.clone();
            let is_on = name == self.routing.layer;
            Self::choice(name.clone(), cx, move |this, _, cx| {
                this.set_copper_layer(name.clone(), cx)
            })
            .on(is_on)
        });
        let obstacles = |label: &'static str, wanted: Obstacles| {
            Self::choice(label, cx, move |this, _, cx| {
                this.routing.obstacles = wanted;
                cx.notify();
            })
            .on(self.routing.obstacles == wanted)
        };
        let open = self.routing.open_connections;
        let autoroute = match open {
            Some(0) => "Autoroute Everything".to_owned(),
            Some(count) => format!("Autoroute Everything ({count} open)"),
            None => "Autoroute Everything".to_owned(),
        };
        vec![
            Tool::Button(
                ToolButton::new(
                    "route",
                    IconName::Wire,
                    "Route Tracks",
                    super::authoring::DrawWire,
                )
                .active(is_routing)
                .unavailable(busy),
            ),
            Tool::Button(
                ToolButton::new("place-via", IconName::Via, "Via, or Change Layer", PlaceVia)
                    .unavailable(busy),
            ),
            Tool::Button(
                ToolButton::new(
                    "copper-area",
                    IconName::CopperArea,
                    "Copper Area",
                    DrawCopperArea,
                )
                .active(is_area)
                .unavailable(busy),
            ),
            Tool::Menu {
                id: "copper-layer",
                label: format!("Layer {}", self.routing.layer).into(),
                choices: layers.collect(),
            },
            Tool::Menu {
                id: "routing",
                label: if busy.is_some() {
                    "Autorouting…".into()
                } else {
                    "Routing".into()
                },
                choices: vec![
                    Self::choice(autoroute, cx, |this, _, cx| this.autoroute(None, cx))
                        .unavailable(busy),
                    Self::choice("Autoroute Selection", cx, |this, _, cx| {
                        this.autoroute(Some(this.selection.clone()), cx)
                    })
                    .unavailable(busy.or(unselected)),
                    Self::choice("Remove Tracks of Selection", cx, |this, _, cx| {
                        let arguments = json!({ "ids": this.selection });
                        this.change("board_unroute_selected", arguments, cx)
                    })
                    .unavailable(busy.or(unselected)),
                    Self::choice("Fill Copper Areas", cx, |this, _, cx| {
                        this.change("zone_fill", json!({}), cx)
                    })
                    .unavailable(busy),
                    obstacles("Go Around Other Tracks", Obstacles::GoAround),
                    obstacles("Push Other Tracks Aside", Obstacles::PushAside),
                    Self::choice("Show Open Connections", cx, |this, _, cx| {
                        this.routing.hides_connections = !this.routing.hides_connections;
                        cx.notify();
                    })
                    .on(!self.routing.hides_connections),
                ],
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reports_what_the_autorouter_left_open() {
        let summary = |connections, routed, stopped: Option<&str>| {
            AutorouteReport {
                connections,
                routed,
                stopped: stopped.map(|reason| json!(reason)),
            }
            .summary()
        };
        assert_eq!(summary(0, 0, None), "There is nothing left to route.");
        assert_eq!(summary(86, 86, None), "Routed all 86 connections.");
        assert!(summary(86, 80, None).contains("did not fit"));
        assert!(summary(86, 80, Some("time_limit")).contains("time ran out"));
    }

    #[test]
    fn test_finds_the_autoroute_report_beside_that_of_the_copper_areas() {
        let reply = json!({
            "output": [
                { "refill_converged": true, "refused": [], "zones": 1 },
                { "connections": 3, "routed": 3, "stopped": null },
            ],
        });
        let routed: Autorouted = serde_json::from_value(reply).unwrap();
        assert_eq!(routed.summary().unwrap(), "Routed all 3 connections.");
    }

    #[test]
    fn test_copper_areas_offer_the_largest_nets_first() {
        let net = |name: &str, pads| BoardNet {
            name: name.into(),
            pads,
        };
        let nets = || BoardNets {
            nets: vec![net("/OUT", 2), net("GND", 40), net("unconnected-(P3)", 1)],
        };
        let ids = |typed: &str| -> Vec<_> {
            let choices = net_choices(typed, nets());
            choices.into_iter().map(|choice| choice.id).collect()
        };
        assert_eq!(ids(""), ["GND", "/OUT"]);
        assert_eq!(ids("ou"), ["/OUT"]);
    }
}
