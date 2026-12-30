use std::{collections::HashMap, ops::Range};

use anyhow::{Context as _, Result, bail, ensure};
use engineering_workbench::camera::{
    Extent, Placement, Plane, Ray, Segment, Vector, Vertex, add, cross, dot, normalized, scaled,
    subtract,
};
use gpui::SharedString;
use serde::Deserialize;

use crate::{
    drawing::{self, Position},
    pictures::{Cloud, DesignCloud, DesignImage, Picture},
};

const GLB_MAGIC: &[u8] = b"glTF";
const GLB_HEADER: usize = 12;
const CHUNK_HEADER: usize = 8;
const UNSIGNED_SHORT: u32 = 5123;
const UNSIGNED_INT: u32 = 5125;
const FLOAT: u32 = 5126;

/// What the engine sends to be drawn, in millimetres.
#[derive(Debug, Default)]
pub struct Part {
    pub vertices: Vec<Vertex>,
    /// The corners of the triangles, face by face.
    pub indices: Vec<u32>,
    pub bodies: Vec<Body>,
    /// The bodies that only show the beads of welds. The engine has no such
    /// bodies, so nothing can be done with them.
    pub beads: Vec<SharedString>,
    pub faces: Vec<Face>,
    pub edges: Vec<Segment>,
    pub sketches: Vec<Sketch>,
    /// The sketch that is being drawn.
    pub active_sketch: Option<Sketch>,
    /// The planes that a person constructed.
    pub planes: Vec<NamedPlane>,
    /// Images and scans to model from.
    pub pictures: Vec<Picture>,
    pub clouds: Vec<Cloud>,
    /// What closes the bodies where a section cuts them.
    pub caps: Vec<Cap>,
    /// The lines along which a section cuts the bodies.
    pub cut_edges: Vec<Segment>,
}

/// Of a freeform shape that is not finished.
const SHAPE_COLOR: [f32; 4] = [0.55, 0.65, 0.78, 1.];
const BEAD_COLOR: [f32; 4] = [0.78, 0.6, 0.32, 1.];
/// Triangles of one face that are tried, for a quick answer on large parts.
const MOST_SAMPLES: usize = 24;
const SLIGHT: f32 = 1e-3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reach {
    Full,
    Part,
    None,
}

#[derive(Debug)]
pub struct Cap {
    pub body: usize,
    pub indices: Range<usize>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NamedPlane {
    pub name: SharedString,
    pub plane: Plane,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoardLayer {
    Copper,
    Lettering,
}

#[derive(Clone, Debug)]
pub struct Body {
    pub name: SharedString,
    /// The names of the placed components that it is in, from the outside.
    pub within: Vec<SharedString>,
    pub color: [f32; 4],
    pub indices: Range<usize>,
}

#[derive(Clone, Debug)]
pub struct Face {
    pub body: usize,
    pub indices: Range<usize>,
    /// Its outline among the edges of the part.
    pub edges: Range<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sketch {
    pub id: u64,
    pub name: SharedString,
    pub plane: Plane,
    pub curves: Vec<SketchCurve>,
    pub points: Vec<SketchPoint>,
    pub dimensions: Vec<SketchDimension>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SketchCurve {
    pub id: SharedString,
    pub is_construction: bool,
    /// Points along the curve, as straight pieces.
    pub points: Vec<Position>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SketchPoint {
    pub id: SharedString,
    pub at: Position,
}

/// A size in a sketch that a person set and can change.
#[derive(Clone, Debug, PartialEq)]
pub struct SketchDimension {
    pub title: String,
    pub parameter: SharedString,
    pub expression: SharedString,
}

#[derive(Deserialize)]
struct Design {
    active_sketch: Option<u64>,
    #[serde(default)]
    planes: Vec<NamedPlane>,
    #[serde(default)]
    beads: Vec<SharedString>,
    #[serde(default)]
    pictures: Vec<DesignImage>,
    #[serde(default)]
    clouds: Vec<DesignCloud>,
    #[serde(default)]
    sketches: Vec<DesignSketch>,
}

#[derive(Deserialize)]
struct DesignSketch {
    id: u64,
    name: SharedString,
    visible: bool,
    world_plane: Option<Plane>,
    #[serde(default)]
    curves: Vec<Curve>,
    #[serde(default)]
    points: Vec<SketchPoint>,
    #[serde(default)]
    constraints: Vec<Constraint>,
}

/// Dimensions are constraints with a parameter.
#[derive(Deserialize)]
struct Constraint {
    #[serde(default)]
    name: String,
    param: Option<SharedString>,
    expression: Option<SharedString>,
}

#[derive(Deserialize)]
struct Curve {
    #[serde(default)]
    id: SharedString,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    construction: bool,
    start_at: Option<Position>,
    end_at: Option<Position>,
    center_at: Option<Position>,
    radius: Option<f64>,
    major_at: Option<Position>,
    minor_radius: Option<f64>,
    points_at: Option<Vec<Position>>,
    /// Whether the points of a spline only pull it.
    #[serde(default)]
    control: bool,
    degree: Option<usize>,
    apex_at: Option<Position>,
    rho: Option<f64>,
}

#[derive(Deserialize)]
struct Gltf {
    #[serde(default)]
    scenes: Vec<Scene>,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    meshes: Vec<Mesh>,
    #[serde(default)]
    materials: Vec<Material>,
    #[serde(default)]
    accessors: Vec<Accessor>,
    #[serde(default, rename = "bufferViews")]
    buffer_views: Vec<BufferView>,
}

#[derive(Deserialize)]
struct Scene {
    #[serde(default)]
    nodes: Vec<usize>,
}

#[derive(Deserialize)]
struct Node {
    #[serde(default)]
    children: Vec<usize>,
    mesh: Option<usize>,
    name: Option<SharedString>,
    matrix: Option<[f32; 16]>,
    translation: Option<Vector>,
    rotation: Option<[f32; 4]>,
    scale: Option<Vector>,
}

#[derive(Deserialize)]
struct Mesh {
    primitives: Vec<Primitive>,
}

#[derive(Deserialize)]
struct Primitive {
    attributes: Attributes,
    indices: usize,
    material: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct Attributes {
    position: usize,
    normal: usize,
}

#[derive(Deserialize)]
struct Material {
    #[serde(rename = "pbrMetallicRoughness")]
    surface: Option<MaterialSurface>,
}

#[derive(Deserialize)]
struct MaterialSurface {
    #[serde(rename = "baseColorFactor")]
    color: Option<[f32; 4]>,
}

#[derive(Deserialize)]
struct Accessor {
    #[serde(rename = "bufferView")]
    view: usize,
    #[serde(default, rename = "byteOffset")]
    offset: usize,
    #[serde(rename = "componentType")]
    component: u32,
    count: usize,
}

#[derive(Deserialize)]
struct BufferView {
    #[serde(default, rename = "byteOffset")]
    offset: usize,
    #[serde(rename = "byteLength")]
    length: usize,
    #[serde(rename = "byteStride")]
    stride: Option<usize>,
}

fn placement_of(node: &Node) -> Placement {
    if let Some(matrix) = node.matrix {
        let column = |index: usize| std::array::from_fn(|axis| matrix[index * 4 + axis]);
        return Placement {
            columns: [column(0), column(1), column(2)],
            origin: column(3),
        };
    }
    let [x, y, z, w] = node.rotation.unwrap_or([0., 0., 0., 1.]);
    let scale = node.scale.unwrap_or([1.; 3]);
    let columns = [
        [
            1. - 2. * (y * y + z * z),
            2. * (x * y + z * w),
            2. * (x * z - y * w),
        ],
        [
            2. * (x * y - z * w),
            1. - 2. * (x * x + z * z),
            2. * (y * z + x * w),
        ],
        [
            2. * (x * z + y * w),
            2. * (y * z - x * w),
            1. - 2. * (x * x + y * y),
        ],
    ];
    Placement {
        columns: std::array::from_fn(|axis| columns[axis].map(|side| side * scale[axis])),
        origin: node.translation.unwrap_or_default(),
    }
}

struct Glb<'a> {
    gltf: Gltf,
    data: &'a [u8],
}

impl<'a> Glb<'a> {
    fn read(file: &'a [u8]) -> Result<Self> {
        ensure!(file.starts_with(GLB_MAGIC), "the shapes are not a GLB file");
        let chunk = |start: usize| {
            let header = file.get(start..start + CHUNK_HEADER)?;
            let length = u32::from_le_bytes(header.first_chunk().copied()?);
            let start = start + CHUNK_HEADER;
            file.get(start..start.checked_add(usize::try_from(length).ok()?)?)
        };
        let text = chunk(GLB_HEADER).context("the shapes end too early")?;
        let data = chunk(GLB_HEADER + CHUNK_HEADER + text.len()).unwrap_or_default();
        Ok(Self {
            gltf: serde_json::from_slice(text)?,
            data,
        })
    }

    fn elements(
        &self,
        accessor: usize,
        component: u32,
        size: usize,
    ) -> Result<impl Iterator<Item = &'a [u8]> + use<'a>> {
        let accessor = self
            .gltf
            .accessors
            .get(accessor)
            .context("the shapes lack a list")?;
        ensure!(
            accessor.component == component,
            "the shapes have numbers of an unknown type"
        );
        let view = self
            .gltf
            .buffer_views
            .get(accessor.view)
            .context("the shapes lack data")?;
        let data = self
            .data
            .get(view.offset..view.offset + view.length)
            .and_then(|data| data.get(accessor.offset..))
            .context("the shapes end too early")?;
        let stride = view.stride.unwrap_or(size).max(1);
        let elements = data.chunks(stride).filter_map(move |data| data.get(..size));
        ensure!(
            elements.clone().count() >= accessor.count,
            "the shapes end too early"
        );
        Ok(elements.take(accessor.count))
    }

    fn vectors(&self, accessor: usize) -> Result<Vec<Vector>> {
        let elements = self.elements(accessor, FLOAT, 12)?;
        Ok(elements
            .map(|bytes| {
                let mut numbers = bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|number| f32::from_le_bytes(*number));
                std::array::from_fn(|_| numbers.next().unwrap_or_default())
            })
            .collect())
    }

    fn indices(&self, accessor: usize) -> Result<Vec<u32>> {
        let kind = self.gltf.accessors.get(accessor);
        match kind.map(|accessor| accessor.component) {
            Some(UNSIGNED_INT) => Ok(self
                .elements(accessor, UNSIGNED_INT, 4)?
                .filter_map(|bytes| Some(u32::from_le_bytes(*bytes.first_chunk()?)))
                .collect()),
            Some(UNSIGNED_SHORT) => Ok(self
                .elements(accessor, UNSIGNED_SHORT, 2)?
                .filter_map(|bytes| Some(u16::from_le_bytes(*bytes.first_chunk()?).into()))
                .collect()),
            _ => bail!("the shapes have corners of an unknown type"),
        }
    }
}

impl Body {
    /// Which layer of a circuit board it is, by the name that the engine gives
    /// it, such as `Silkscreen F.SilkS`.
    pub fn layer(&self) -> Option<BoardLayer> {
        if self.name.contains(".SilkS") {
            Some(BoardLayer::Lettering)
        } else if self.name.contains(".Cu") {
            Some(BoardLayer::Copper)
        } else {
            None
        }
    }
}

impl Part {
    /// Reads the text about the design and the GLB file that follows it, as
    /// the SolidCraft adapter describes.
    pub fn read(scene: &[u8]) -> Result<Self> {
        let (length, rest) = scene
            .split_first_chunk()
            .context("the engine sent no design")?;
        let (text, shapes) = rest
            .split_at_checked(usize::try_from(u32::from_le_bytes(*length))?)
            .context("the engine sent only a part of the design")?;
        let mut part = Self::default();
        part.read_sketches(serde_json::from_slice(text)?);
        if !shapes.is_empty() {
            let glb = Glb::read(shapes)?;
            let root = glb.gltf.scenes.first();
            for node in root.map(|scene| scene.nodes.as_slice()).unwrap_or_default() {
                // The root only turns the part and its units to those of the
                // format. Zee draws what is inside, in millimetres and with
                // the Z axis up.
                let node = glb
                    .gltf
                    .nodes
                    .get(*node)
                    .context("the shapes lack a node")?;
                for child in &node.children {
                    part.read_node(&glb, *child, Placement::NONE, &[])?;
                }
            }
        }
        Ok(part)
    }

    fn read_sketches(&mut self, design: Design) {
        self.planes = design.planes;
        self.beads = design.beads;
        self.pictures = design.pictures.into_iter().map(DesignImage::read).collect();
        self.clouds = design.clouds.into_iter().map(DesignCloud::read).collect();
        for sketch in design.sketches {
            let is_active = design.active_sketch == Some(sketch.id);
            let Some(plane) = sketch.world_plane.filter(|_| sketch.visible || is_active) else {
                continue;
            };
            let dimensions = sketch.constraints.into_iter().filter_map(|constraint| {
                Some(SketchDimension {
                    title: constraint.name.replace("Dimension", ""),
                    parameter: constraint.param?,
                    expression: constraint.expression?,
                })
            });
            let sketch = Sketch {
                id: sketch.id,
                name: sketch.name,
                plane,
                dimensions: dimensions.collect(),
                curves: sketch
                    .curves
                    .into_iter()
                    .map(|curve| SketchCurve {
                        points: curve.points(),
                        is_construction: curve.construction,
                        id: curve.id,
                    })
                    .collect(),
                points: sketch.points,
            };
            if is_active {
                self.active_sketch = Some(sketch);
            } else {
                self.sketches.push(sketch);
            }
        }
    }

    fn read_node(
        &mut self,
        glb: &Glb,
        node: usize,
        outer: Placement,
        within: &[SharedString],
    ) -> Result<()> {
        ensure!(
            within.len() <= glb.gltf.nodes.len(),
            "the shapes contain themselves"
        );
        let node = glb.gltf.nodes.get(node).context("the shapes lack a node")?;
        let placement = placement_of(node).within(&outer);
        if let Some(mesh) = node.mesh {
            let mesh = glb
                .gltf
                .meshes
                .get(mesh)
                .context("the shapes lack a body")?;
            for primitive in &mesh.primitives {
                let name = node.name.clone().unwrap_or_default();
                self.read_body(glb, primitive, name, within, placement)?;
            }
        }
        let name = node.name.clone().unwrap_or_default();
        let within = [within, &[name]].concat();
        for child in &node.children {
            self.read_node(glb, *child, placement, &within)?;
        }
        Ok(())
    }

    fn read_body(
        &mut self,
        glb: &Glb,
        primitive: &Primitive,
        name: SharedString,
        within: &[SharedString],
        placement: Placement,
    ) -> Result<()> {
        let positions = glb.vectors(primitive.attributes.position)?;
        let normals = glb.vectors(primitive.attributes.normal)?;
        ensure!(
            positions.len() == normals.len(),
            "a body has corners without a direction"
        );
        let first = u32::try_from(self.vertices.len())?;
        let count = u32::try_from(positions.len())?;
        let vertices = positions.into_iter().zip(normals);
        self.vertices
            .extend(vertices.map(|(position, normal)| Vertex {
                position: placement.point(position),
                normal: normalized(placement.direction(normal)),
            }));
        let corners = glb.indices(primitive.indices)?;
        ensure!(
            corners.iter().all(|corner| *corner < count),
            "a body has a triangle without a corner"
        );
        let (triangles, _) = corners.as_chunks::<3>();

        let body = self.bodies.len();
        let start = self.indices.len();
        for face in faces_of(triangles, count as usize) {
            let face_start = self.indices.len();
            let edge_start = self.edges.len();
            let mut sides: HashMap<(u32, u32), usize> = HashMap::new();
            for triangle in &face {
                for (one, other) in sides_of(triangle) {
                    *sides.entry((one.min(other), one.max(other))).or_default() += 1;
                }
                self.indices
                    .extend(triangle.iter().map(|corner| first + corner));
            }
            // A side of one triangle only is where the face ends.
            let position = |corner: u32| {
                let vertex = self.vertices.get((first + corner) as usize);
                vertex.map(|vertex| vertex.position)
            };
            let mut ends: Vec<_> = sides
                .into_iter()
                .filter(|(_, count)| *count == 1)
                .map(|(side, _)| side)
                .collect();
            ends.sort_unstable();
            self.edges
                .extend(ends.into_iter().filter_map(|(start, end)| {
                    Some(Segment {
                        start: position(start)?,
                        end: position(end)?,
                    })
                }));
            self.faces.push(Face {
                body,
                indices: face_start..self.indices.len(),
                edges: edge_start..self.edges.len(),
            });
        }
        let material = primitive
            .material
            .and_then(|material| glb.gltf.materials.get(material));
        let color = material
            .and_then(|material| material.surface.as_ref()?.color)
            .unwrap_or([0.5, 0.5, 0.5, 1.]);
        let [red, green, blue, alpha] = color;
        let color = if self.beads.contains(&name) {
            BEAD_COLOR
        } else {
            [screen(red), screen(green), screen(blue), alpha]
        };
        self.bodies.push(Body {
            name,
            within: within.to_vec(),
            color,
            indices: start..self.indices.len(),
        });
        Ok(())
    }

    pub fn extent(&self) -> Option<Extent> {
        let sketches = self.sketches.iter().chain(&self.active_sketch);
        let segments = sketches.flat_map(|sketch| sketch.segments());
        let ends = segments.flat_map(|segment| [segment.start, segment.end]);
        let corners = self.vertices.iter().map(|vertex| vertex.position);
        Extent::around(corners.chain(ends).chain(self.picture_corners()))
    }

    /// The outermost points of the images and scans that show.
    pub fn picture_corners(&self) -> impl Iterator<Item = Vector> {
        let pictures = self.pictures.iter().filter(|picture| picture.is_visible);
        let clouds = self.clouds.iter().filter(|cloud| cloud.is_visible);
        pictures
            .filter_map(|picture| picture.corners)
            .flatten()
            .chain(clouds.flat_map(|cloud| cloud.corners()))
    }

    /// The names of the bodies in a component, by the name of its place.
    pub fn bodies_within(&self, placed: &SharedString) -> Vec<SharedString> {
        let bodies = self.bodies.iter();
        bodies
            .filter(|body| body.within.contains(placed))
            .map(|body| body.name.clone())
            .collect()
    }

    /// Only the bodies that another part does not have.
    pub fn added_to(&self, other: &Self) -> Self {
        let key = |body: &Body| (body.name.clone(), body.indices.len());
        let mut known: HashMap<(SharedString, usize), usize> = HashMap::new();
        for body in &other.bodies {
            *known.entry(key(body)).or_default() += 1;
        }
        self.bodies_that(|body| {
            let count = known.get_mut(&key(body));
            match count.filter(|count| **count > 0) {
                Some(count) => {
                    *count -= 1;
                    false
                }
                None => true,
            }
        })
    }

    /// The part without some of its bodies.
    pub fn without(&self, is_hidden: impl Fn(&Body) -> bool) -> Self {
        Self {
            sketches: self.sketches.clone(),
            active_sketch: self.active_sketch.clone(),
            planes: self.planes.clone(),
            ..self.bodies_that(|body| !is_hidden(body))
        }
    }

    /// The part with one more body, or that body alone. Its name is empty, since
    /// the engine does not know it.
    pub fn with_shape(&self, keeps_bodies: bool, vertices: &[Vertex], indices: &[u32]) -> Self {
        let mut part = if keeps_bodies {
            Self {
                vertices: self.vertices.clone(),
                indices: self.indices.clone(),
                bodies: self.bodies.clone(),
                faces: self.faces.clone(),
                edges: self.edges.clone(),
                ..Self::default()
            }
        } else {
            Self::default()
        };
        part.sketches = self.sketches.clone();
        let (first, start) = (part.vertices.len() as u32, part.indices.len());
        part.vertices.extend_from_slice(vertices);
        part.indices
            .extend(indices.iter().map(|corner| first + corner));
        let edges = part.edges.len();
        part.faces.push(Face {
            body: part.bodies.len(),
            indices: start..part.indices.len(),
            edges: edges..edges,
        });
        part.bodies.push(Body {
            name: SharedString::default(),
            within: Vec::new(),
            color: SHAPE_COLOR,
            indices: start..part.indices.len(),
        });
        part
    }

    fn bodies_that(&self, mut is_kept: impl FnMut(&Body) -> bool) -> Self {
        let mut kept = Self::default();
        let mut places: HashMap<u32, u32> = HashMap::new();
        let mut faces = self.faces.iter().peekable();
        for (index, body) in self.bodies.iter().enumerate() {
            let is_kept = is_kept(body);
            let start = kept.indices.len();
            while let Some(face) = faces.next_if(|face| face.body == index) {
                if !is_kept {
                    continue;
                }
                let (first, first_edge) = (kept.indices.len(), kept.edges.len());
                let corners = self.indices.get(face.indices.clone()).unwrap_or_default();
                for corner in corners {
                    if let Some(vertex) = self.vertices.get(*corner as usize) {
                        let next = kept.vertices.len() as u32;
                        let place = *places.entry(*corner).or_insert(next);
                        if place == next {
                            kept.vertices.push(*vertex);
                        }
                        kept.indices.push(place);
                    }
                }
                let edges = self.edges.get(face.edges.clone()).unwrap_or_default();
                kept.edges.extend_from_slice(edges);
                kept.faces.push(Face {
                    body: kept.bodies.len(),
                    indices: first..kept.indices.len(),
                    edges: first_edge..kept.edges.len(),
                });
            }
            if is_kept {
                kept.bodies.push(Body {
                    name: body.name.clone(),
                    within: body.within.clone(),
                    color: body.color,
                    indices: start..kept.indices.len(),
                });
            }
        }
        kept
    }

    /// The edges of each body, by its place in the list.
    pub fn body_edges(&self) -> Vec<Range<usize>> {
        let mut edges = vec![0..0; self.bodies.len()];
        for face in &self.faces {
            if let Some(range) = edges.get_mut(face.body) {
                if range.start == range.end {
                    *range = face.edges.clone();
                } else {
                    range.end = range.end.max(face.edges.end);
                }
            }
        }
        edges
    }

    /// Around the bodies only.
    pub fn solid_extent(&self) -> Option<Extent> {
        Extent::around(self.vertices.iter().map(|vertex| vertex.position))
    }

    /// The nearest face on a line, and where the line meets it. Where a body is
    /// cut there is no face.
    pub fn is_bead(&self, body: usize) -> bool {
        let body = self.bodies.get(body);
        body.is_some_and(|body| self.beads.contains(&body.name))
    }

    /// Whether a straight tool that comes from a direction gets to each face.
    pub fn reached_from(&self, from: Vector) -> Vec<Reach> {
        let from = normalized(from);
        let size = self.extent().map_or(1., |extent| {
            let sides = subtract(extent.max, extent.min);
            dot(sides, sides).sqrt()
        });
        let faces = self.faces.iter().enumerate();
        let faces = faces.map(|(index, face)| {
            let corners = self.indices.get(face.indices.clone()).unwrap_or_default();
            let triangles = corners.as_chunks::<3>().0;
            let step = triangles.len().div_ceil(MOST_SAMPLES).max(1);
            let (mut reached, mut hidden) = (false, false);
            for triangle in triangles.iter().step_by(step) {
                let corners = triangle.map(|corner| self.vertices.get(corner as usize));
                let [Some(one), Some(two), Some(three)] = corners else {
                    continue;
                };
                let all = [one, two, three];
                let mean = |value: fn(&Vertex) -> Vector| {
                    let sum = all.map(value).into_iter().reduce(add);
                    scaled(sum.unwrap_or_default(), 1. / 3.)
                };
                let (middle, normal) = (mean(|it| it.position), mean(|it| it.normal));
                // A wall along the tool counts: its side can cut there. Start a
                // hair outside, or else the wall would be in its own way.
                let is_open = dot(normalized(normal), from) > -SLIGHT && {
                    let outside = add(middle, scaled(normalized(normal), size * SLIGHT));
                    let origin = add(outside, scaled(from, 2. * size));
                    let ray = Ray {
                        origin,
                        direction: scaled(from, -1.),
                    };
                    self.face_at(ray).is_none_or(|(face, point)| {
                        let above = dot(subtract(point, outside), from);
                        face == index || above < size * SLIGHT
                    })
                };
                reached |= is_open;
                hidden |= !is_open;
            }
            match (reached, hidden) {
                (true, false) => Reach::Full,
                (true, true) => Reach::Part,
                _ => Reach::None,
            }
        });
        faces.collect()
    }

    pub fn face_at(&self, ray: Ray) -> Option<(usize, Vector)> {
        let (face, point) = self.surface_at(ray)?;
        Some((face?, point))
    }

    /// Like `face_at`, but it also finds where a body is cut.
    pub fn surface_at(&self, ray: Ray) -> Option<(Option<usize>, Vector)> {
        let mut nearest: Option<(Option<usize>, f32)> = None;
        let faces = self.faces.iter().enumerate();
        let faces = faces.filter(|(_, face)| !self.is_bead(face.body));
        let faces = faces.map(|(index, face)| (Some(index), &face.indices));
        let caps = self.caps.iter().map(|cap| (None, &cap.indices));
        for (index, indices) in faces.chain(caps) {
            let corners = self.indices.get(indices.clone()).unwrap_or_default();
            for triangle in corners.as_chunks::<3>().0 {
                let corners = triangle.map(|corner| self.vertices.get(corner as usize));
                let [Some(one), Some(two), Some(three)] = corners else {
                    continue;
                };
                let hit = distance_to(ray, [one.position, two.position, three.position]);
                if let Some(distance) = hit
                    && nearest.is_none_or(|(_, nearest)| distance < nearest)
                {
                    nearest = Some((index, distance));
                }
            }
        }
        nearest.map(|(face, distance)| (face, ray.at(distance)))
    }
}

impl Sketch {
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        let curves = self.curves.iter();
        curves.flat_map(|curve| segments_along(self.plane, &curve.points))
    }
}

pub fn point_on(plane: Plane, position: Position) -> Vector {
    plane.point_at(position.map(|side| side as f32))
}

pub fn segments_along(plane: Plane, points: &[Position]) -> Vec<Segment> {
    points
        .windows(2)
        .map(|ends| Segment {
            start: point_on(plane, ends[0]),
            end: point_on(plane, ends[1]),
        })
        .collect()
}

impl Curve {
    /// Points along the curve, as straight pieces. Kinds that Zee does not
    /// know yet are left out.
    fn points(&self) -> Vec<Position> {
        let known = match self.kind.as_str() {
            "line" => self
                .start_at
                .zip(self.end_at)
                .map(|(start, end)| vec![start, end]),
            "circle" => self
                .center_at
                .zip(self.radius)
                .map(|(center, radius)| drawing::arc(center, radius, 0., std::f64::consts::TAU)),
            "arc" => self
                .center_at
                .zip(self.radius)
                .zip(self.start_at.zip(self.end_at))
                .map(|((center, radius), (start, end))| {
                    drawing::arc_between(center, radius, [start, end])
                }),
            "ellipse" => self
                .center_at
                .zip(self.major_at)
                .zip(self.minor_radius)
                .map(|((center, major), minor)| drawing::ellipse(center, major, minor)),
            "spline" => self.points_at.as_ref().map(|points| {
                if self.control {
                    drawing::control_spline(points, self.degree.unwrap_or(3))
                } else {
                    drawing::fitted_spline(points)
                }
            }),
            "conic" => {
                self.start_at
                    .zip(self.apex_at)
                    .zip(self.end_at)
                    .map(|((start, apex), end)| {
                        drawing::conic([start, apex, end], self.rho.unwrap_or(0.5))
                    })
            }
            _ => None,
        };
        known.unwrap_or_default()
    }
}

fn sides_of([one, two, three]: &[u32; 3]) -> [(u32, u32); 3] {
    [(*one, *two), (*two, *three), (*three, *one)]
}

/// The engine gives each face corners of its own, so triangles that share
/// corners belong to the same face.
fn faces_of(triangles: &[[u32; 3]], corner_count: usize) -> Vec<Vec<[u32; 3]>> {
    let mut parents: Vec<usize> = (0..corner_count).collect();
    fn root(parents: &mut [usize], mut corner: usize) -> usize {
        while parents[corner] != corner {
            parents[corner] = parents[parents[corner]];
            corner = parents[corner];
        }
        corner
    }
    for [one, two, three] in triangles {
        let first = root(&mut parents, *one as usize);
        for corner in [two, three] {
            let other = root(&mut parents, *corner as usize);
            parents[other] = first;
        }
    }
    let mut faces: Vec<Vec<[u32; 3]>> = Vec::new();
    let mut known: HashMap<usize, usize> = HashMap::new();
    for triangle in triangles {
        let face = *known
            .entry(root(&mut parents, triangle[0] as usize))
            .or_insert_with(|| {
                faces.push(Vec::new());
                faces.len() - 1
            });
        faces[face].push(*triangle);
    }
    faces
}

/// How far along a line it meets a triangle, seen from either side.
pub fn distance_to(ray: Ray, [one, two, three]: [Vector; 3]) -> Option<f32> {
    let (first, second) = (subtract(two, one), subtract(three, one));
    let across = cross(ray.direction, second);
    let area = dot(first, across);
    if area.abs() < 1e-9 {
        return None;
    }
    let from = subtract(ray.origin, one);
    let u = dot(from, across) / area;
    let around = cross(from, first);
    let v = dot(ray.direction, around) / area;
    if u < 0. || v < 0. || u + v > 1. {
        return None;
    }
    Some(dot(second, around) / area)
}

/// The format has linear colors, the screen does not.
fn screen(color: f32) -> f32 {
    if color <= 0.003_130_8 {
        color * 12.92
    } else {
        1.055 * color.powf(1. / 2.4) - 0.055
    }
}

#[cfg(test)]
pub mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// Two square faces at a right angle, as the engine sends them.
    pub fn scene(design: Value) -> Vec<u8> {
        let corners: [[f32; 6]; 8] = [
            [0., 0., 10., 0., 0., 1.],
            [20., 0., 10., 0., 0., 1.],
            [20., 20., 10., 0., 0., 1.],
            [0., 20., 10., 0., 0., 1.],
            [0., 0., 0., 0., -1., 0.],
            [20., 0., 0., 0., -1., 0.],
            [20., 0., 10., 0., -1., 0.],
            [0., 0., 10., 0., -1., 0.],
        ];
        let indices: [u32; 12] = [0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
        let mut data: Vec<u8> = corners
            .iter()
            .flat_map(|corner| corner[..3].iter().chain(&corner[3..]))
            .flat_map(|number| number.to_le_bytes())
            .collect();
        let vertices = data.len();
        data.extend(indices.iter().flat_map(|index| index.to_le_bytes()));
        let gltf = json!({
            "scenes": [{ "nodes": [0] }],
            "nodes": [
                { "children": [1], "scale": [0.001, 0.001, 0.001] },
                { "mesh": 0, "name": "Body1", "translation": [0, 0, 5] },
            ],
            "meshes": [{ "primitives": [
                { "attributes": { "POSITION": 0, "NORMAL": 1 }, "indices": 2, "material": 0 },
            ] }],
            "materials": [
                { "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } },
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 8 },
                { "bufferView": 0, "byteOffset": 12, "componentType": 5126, "count": 8 },
                { "bufferView": 1, "componentType": 5125, "count": 12 },
            ],
            "bufferViews": [
                { "byteOffset": 0, "byteLength": vertices, "byteStride": 24 },
                { "byteOffset": vertices, "byteLength": data.len() - vertices },
            ],
        });
        let mut text = gltf.to_string().into_bytes();
        text.resize(text.len().next_multiple_of(4), b' ');
        let length = |bytes: &[u8]| u32::try_from(bytes.len()).unwrap().to_le_bytes();
        let design = design.to_string().into_bytes();
        let mut scene = length(&design).to_vec();
        scene.extend(design);
        scene.extend(b"glTF\x02\0\0\0\0\0\0\0");
        scene.extend(length(&text));
        scene.extend(b"JSON");
        scene.extend(text);
        scene.extend(length(&data));
        scene.extend(b"BIN\0");
        scene.extend(data);
        scene
    }

    #[test]
    fn test_reads_faces_edges_and_colors() {
        let part = Part::read(&scene(json!({ "active_sketch": null }))).unwrap();
        assert_eq!(part.faces.len(), 2);
        assert_eq!(part.edges.len(), 8);
        assert_eq!(part.bodies.len(), 1);
        assert_eq!(part.bodies[0].name, "Body1");
        let color = part.bodies[0].color.map(|side| (side * 255.).round());
        assert_eq!(color, [255., 0., 0., 255.]);
        assert_eq!(
            part.extent(),
            Some(Extent {
                min: [0., 0., 5.],
                max: [20., 20., 15.],
            })
        );
        let down = Ray {
            origin: [3., 4., 0.],
            direction: [0., 0., -1.],
        };
        assert_eq!(part.face_at(down), Some((0, [3., 4., 15.])));
        let beside = Ray {
            origin: [30., 4., 0.],
            ..down
        };
        assert_eq!(part.face_at(beside), None);
    }

    #[test]
    fn test_reads_the_sketches_that_show() {
        let plane = json!({ "origin": [0, 0, 5], "x_dir": [1, 0, 0], "y_dir": [0, 1, 0] });
        let sketch = |id: u64, visible: bool, curves: Value| {
            json!({
                "id": id, "name": "Sketch", "visible": visible,
                "world_plane": plane, "curves": curves,
            })
        };
        let line = json!({ "type": "line", "start_at": [1, 2], "end_at": [3, 4] });
        let half = json!({
            "type": "arc", "center_at": [0, 0], "radius": 2,
            "start_at": [2, 0], "end_at": [-2, 0],
        });
        let design = json!({ "active_sketch": 3, "sketches": [
            sketch(1, false, json!([line])),
            sketch(2, true, json!([line, { "type": "spline" }])),
            sketch(3, false, json!([half])),
        ] });
        let part = Part::read(&scene(design)).unwrap();
        assert_eq!(part.sketches.len(), 1);
        assert_eq!(
            part.sketches[0].segments().collect::<Vec<_>>(),
            [Segment {
                start: [1., 2., 5.],
                end: [3., 4., 5.],
            }]
        );
        let half: Vec<_> = part.active_sketch.unwrap().segments().collect();
        let top = half[half.len() / 2].start;
        assert!((top[1] - 2.).abs() < 1e-3, "{top:?}");
    }

    #[test]
    fn test_refuses_shapes_that_end_early() {
        let whole = scene(json!({ "active_sketch": null }));
        assert!(Part::read(&[]).is_err());
        for end in [2, 10, whole.len() - 200, whole.len() - 1] {
            assert!(Part::read(&whole[..end]).is_err(), "{end}");
        }
    }
}
