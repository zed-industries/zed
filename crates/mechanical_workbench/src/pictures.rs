//! Images and 3D scans that lie in a design to model from.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError, Weak},
};

use anyhow::{Context as _, Result, ensure};
use engineering_workbench::camera::{
    Extent, Placement, Plane, Segment, Vector, add, scaled, subtract,
};
use image::{DynamicImage, metadata::Orientation};
use serde::Deserialize;
use serde_json::json;
use ui::{Tooltip, prelude::*};

use crate::{
    PartCanvas,
    view_options::{Layer, ViewOptions},
};

/// More pixels than this along a side would not show on a screen.
const MOST_PIXELS: u32 = 4096;
const POINTS_MAGIC: &[u8] = b"SCPNTS01";
const POINTS_HEADER: usize = 24;
const PLAIN: [f32; 3] = [0.59, 0.63, 0.69];

/// A picture as rows of red, green, blue, and alpha.
#[derive(Debug)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub colors: Vec<u8>,
}

/// Matches `CloudPoint` in the shaders of `part_renderer.rs`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudPoint {
    pub position: Vector,
    pub color: [u8; 4],
}

#[derive(Debug)]
pub struct Points {
    pub points: Vec<CloudPoint>,
    extent: Option<Extent>,
}

#[derive(Clone, Debug)]
pub struct Picture {
    pub id: u64,
    pub name: SharedString,
    pub is_visible: bool,
    pub opacity: f32,
    /// From the bottom left around to the top left. The engine can put an image
    /// where Zee cannot follow, and then there are none.
    pub corners: Option<[Vector; 4]>,
    pub pixels: Option<Arc<Pixels>>,
}

#[derive(Clone, Debug)]
pub struct Cloud {
    pub id: u64,
    pub name: SharedString,
    pub is_visible: bool,
    /// The size of a point on the screen.
    pub point_size: f32,
    pub placement: Placement,
    pub points: Option<Arc<Points>>,
}

/// An image in the file of a design, with the plane that it is on.
#[derive(Deserialize)]
pub struct DesignImage {
    id: u64,
    name: SharedString,
    file: PathBuf,
    plane: Option<Plane>,
    /// The corners at the bottom left, bottom right, and top left, if the engine
    /// tells them in place of the plane.
    #[serde(default)]
    frame: Option<[Vector; 3]>,
    center: [f32; 2],
    width: f32,
    height: Option<f32>,
    #[serde(default)]
    angle: f32,
    opacity: f32,
    #[serde(default)]
    flip: bool,
    #[serde(default = "yes")]
    visible: bool,
    #[serde(default = "as_stored")]
    orientation: u8,
    /// The component whose place it moves with, or the design itself.
    #[serde(default)]
    component: u64,
}

#[derive(Deserialize)]
pub struct DesignCloud {
    id: u64,
    name: SharedString,
    file: PathBuf,
    origin: Vector,
    transform: Option<[[f32; 4]; 4]>,
    point_size: f32,
    #[serde(default)]
    color_by: ColorBy,
    color: Option<[f32; 3]>,
    height_range: Option<[f32; 2]>,
    #[serde(default = "yes")]
    visible: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ColorBy {
    #[default]
    File,
    Single,
    Height,
    #[serde(other)]
    Other,
}

fn yes() -> bool {
    true
}

fn as_stored() -> u8 {
    1
}

/// What was read stays for as long as something shows it, because the engine
/// sends the whole design after every change.
struct Kept<T>(Mutex<HashMap<String, Weak<T>>>);

impl<T> Kept<T> {
    fn get(&self, key: String, read: impl FnOnce() -> Result<T>) -> Result<Arc<T>> {
        let kept = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = kept().get(&key).and_then(Weak::upgrade) {
            return Ok(known);
        }
        let new = Arc::new(read()?);
        let mut kept = kept();
        kept.retain(|_, old| old.strong_count() > 0);
        kept.insert(key, Arc::downgrade(&new));
        Ok(new)
    }
}

static PIXELS: LazyLock<Kept<Pixels>> = LazyLock::new(|| Kept(Mutex::default()));
static POINTS: LazyLock<Kept<Points>> = LazyLock::new(|| Kept(Mutex::default()));

fn read_pixels(file: &Path, orientation: u8) -> Result<Pixels> {
    let bytes = std::fs::read(file)?;
    let mut image = image::load_from_memory(&bytes)?;
    if image.width().max(image.height()) > MOST_PIXELS {
        image = image.thumbnail(MOST_PIXELS, MOST_PIXELS);
    }
    image.apply_orientation(
        Orientation::from_exif(orientation).unwrap_or(Orientation::NoTransforms),
    );
    let image = DynamicImage::into_rgba8(image);
    Ok(Pixels {
        width: image.width(),
        height: image.height(),
        colors: image.into_raw(),
    })
}

/// From blue for low over green to red for high.
fn color_of_height(share: f32) -> [f32; 3] {
    let share = share.clamp(0., 1.) * 4.;
    let ramp = |middle: f32| (2. - (share - middle).abs()).clamp(0., 1.);
    [ramp(4.), ramp(2.), ramp(0.)]
}

/// Reads the points of a scan from the way in which a design file keeps them:
/// how many there are, whether they have colours, then the points and colours.
fn read_points(content: &[u8], cloud: &DesignCloud, placement: &Placement) -> Result<Points> {
    let header = content
        .split_at_checked(POINTS_HEADER)
        .filter(|(header, _)| header.starts_with(POINTS_MAGIC));
    let (header, rest) = header.context("this version of SolidCraft keeps scans differently")?;
    let count: [u8; 8] = *header[POINTS_MAGIC.len()..]
        .first_chunk()
        .context("the scan ends too early")?;
    let count = usize::try_from(u64::from_le_bytes(count))?;
    let length = count.checked_mul(12).context("the scan is too large")?;
    let (positions, colors) = rest
        .split_at_checked(length)
        .context("the scan ends too early")?;
    let (numbers, _) = positions.as_chunks::<4>();
    let (positions, _) = numbers.as_chunks::<3>();
    let positions: Vec<Vector> = positions
        .iter()
        .map(|position| position.map(f32::from_le_bytes))
        .collect();
    let (colors, _) = colors.as_chunks::<3>();
    ensure!(
        colors.is_empty() || colors.len() >= count,
        "the scan ends too early"
    );

    let height = |position: &Vector| placement.point(*position)[2];
    let range = match (cloud.color_by, cloud.height_range) {
        (ColorBy::Height, None) => {
            let mut heights: Vec<_> = positions.iter().map(height).collect();
            heights.sort_unstable_by(f32::total_cmp);
            // A few stray points should not take all of the colours.
            let at = |share: f32| {
                let last = heights.len().saturating_sub(1);
                heights.get((last as f32 * share) as usize).copied()
            };
            at(0.02).zip(at(0.98)).map(|(low, high)| [low, high])
        }
        (_, range) => range,
    };
    let bytes = |color: [f32; 3]| color.map(|part| (part.clamp(0., 1.) * 255.).round() as u8);
    let plain = bytes(cloud.color.unwrap_or(PLAIN));
    let color_of = |index: usize, position: &Vector| match cloud.color_by {
        ColorBy::File => colors.get(index).copied().unwrap_or(bytes(PLAIN)),
        ColorBy::Single | ColorBy::Other => plain,
        ColorBy::Height => {
            let [low, high] = range.unwrap_or_default();
            bytes(color_of_height(
                (height(position) - low) / (high - low).max(1e-6),
            ))
        }
    };
    let points = positions.iter().enumerate().map(|(index, position)| {
        let [red, green, blue] = color_of(index, position);
        CloudPoint {
            position: *position,
            color: [red, green, blue, 255],
        }
    });
    Ok(Points {
        points: points.collect(),
        extent: Extent::around(positions),
    })
}

impl Points {
    #[cfg(test)]
    pub fn of(points: Vec<CloudPoint>) -> Self {
        let extent = Extent::around(points.iter().map(|point| point.position));
        Self { points, extent }
    }
}

impl DesignImage {
    pub fn read(self) -> Picture {
        let key = format!("{} {}", self.file.display(), self.orientation);
        let pixels = PIXELS.get(key, || read_pixels(&self.file, self.orientation));
        let pixels = pixels
            .inspect_err(|error| log::warn!("could not read the image {}: {error:#}", self.name))
            .ok();
        let corners = self
            .plane
            .filter(|_| self.component == 0)
            .zip(pixels.as_ref());
        let corners = corners.map(|(plane, pixels)| {
            let height = self.height.unwrap_or_else(|| {
                self.width * pixels.height as f32 / (pixels.width as f32).max(1.)
            });
            let (sine, cosine) = self.angle.sin_cos();
            let right = if self.flip { -0.5 } else { 0.5 } * self.width;
            let top = height / 2.;
            [[-right, -top], [right, -top], [right, top], [-right, top]].map(|[x, y]| {
                let [across, up] = self.center;
                plane.point_at([across + x * cosine - y * sine, up + x * sine + y * cosine])
            })
        });
        let framed = self.frame.map(|[bottom_left, bottom_right, top_left]| {
            let top_right = add(bottom_right, subtract(top_left, bottom_left));
            if self.flip {
                [bottom_right, bottom_left, top_left, top_right]
            } else {
                [bottom_left, bottom_right, top_right, top_left]
            }
        });
        let corners = framed.or(corners);
        Picture {
            id: self.id,
            name: self.name,
            is_visible: self.visible,
            opacity: self.opacity,
            corners,
            pixels,
        }
    }
}

impl DesignCloud {
    pub fn read(self) -> Cloud {
        let mut placement = Placement::NONE;
        if let Some([x, y, z, origin]) = self.transform {
            let seen = |[x, y, z, _]: [f32; 4]| [x, y, z];
            placement = Placement {
                columns: [seen(x), seen(y), seen(z)],
                origin: seen(origin),
            };
        }
        placement.origin = placement.point(self.origin);
        let look = (self.color_by, self.color, self.height_range);
        // The height of a point depends on where the scan is.
        let place = (self.color_by == ColorBy::Height).then_some(placement);
        let key = format!("{} {look:?} {place:?}", self.file.display());
        let points = POINTS.get(key, || {
            read_points(&std::fs::read(&self.file)?, &self, &placement)
        });
        Cloud {
            points: points
                .inspect_err(|error| log::warn!("could not read the scan {}: {error:#}", self.name))
                .ok(),
            id: self.id,
            name: self.name,
            is_visible: self.visible,
            point_size: self.point_size,
            placement,
        }
    }
}

impl Cloud {
    pub fn corners(&self) -> impl Iterator<Item = Vector> {
        let extent = self.points.as_ref().and_then(|points| points.extent);
        let corners = extent.into_iter().flat_map(|extent| extent.corners());
        corners.map(|corner| self.placement.point(corner))
    }
}

/// Something in the list of images and scans.
struct Listed {
    is_scan: bool,
    id: u64,
    name: SharedString,
    is_visible: bool,
    trouble: Option<&'static str>,
}

impl PartCanvas {
    pub(crate) fn picture_names(&self) -> Vec<SharedString> {
        let pictures = self.part.iter().flat_map(|part| &part.pictures);
        pictures.map(|picture| picture.name.clone()).collect()
    }

    pub(crate) fn scan_names(&self) -> Vec<SharedString> {
        let clouds = self.part.iter().flat_map(|part| &part.clouds);
        clouds.map(|cloud| cloud.name.clone()).collect()
    }

    pub(crate) fn render_pictures(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let part = self.part.as_ref()?;
        let images = part.pictures.iter().map(|picture| Listed {
            is_scan: false,
            id: picture.id,
            name: picture.name.clone(),
            is_visible: picture.is_visible,
            trouble: match (&picture.pixels, picture.corners) {
                (None, _) => Some("This image cannot be read"),
                (_, None) => Some("Zee cannot show an image on this plane yet"),
                _ => None,
            },
        });
        let scans = part.clouds.iter().map(|cloud| Listed {
            is_scan: true,
            id: cloud.id,
            name: cloud.name.clone(),
            is_visible: cloud.is_visible,
            trouble: cloud.points.is_none().then_some("This scan cannot be read"),
        });
        let listed: Vec<_> = images.chain(scans).collect();
        if listed.is_empty() || self.active_plane().is_some() {
            return None;
        }
        let is_hidden = !ViewOptions::of(cx).shows(Layer::Pictures);
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let rows = listed.into_iter().enumerate().map(|(index, item)| {
            let (command, name) = if item.is_scan {
                ("pointcloud", "cloud")
            } else {
                ("canvas", "canvas")
            };
            let (edit, delete) = match command {
                "pointcloud" => ("pointcloud.edit", "pointcloud.delete"),
                _ => ("canvas.edit", "canvas.delete"),
            };
            let (id, is_visible) = (item.id, item.is_visible);
            let (icon, tip) = if is_visible {
                (IconName::Eye, "Hide")
            } else {
                (IconName::EyeOff, "Show")
            };
            let kind = if item.is_scan {
                IconName::Crosshair
            } else {
                IconName::Image
            };
            h_flex()
                .w_full()
                .gap_1()
                .child(Icon::new(kind).size(IconSize::Small).color(Color::Muted))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(small(item.name).truncate())
                        .children(
                            item.trouble
                                .map(|trouble| small(trouble.into()).color(Color::Warning)),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("picture-visible-{index}"))
                        .child(
                            IconButton::new(("picture-visible", index), icon)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text(tip))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let shown = json!({ name: id, "visible": !is_visible });
                                    this.change(edit, shown, cx);
                                })),
                        ),
                )
                .child(
                    IconButton::new(("picture-remove", index), IconName::Trash)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text("Delete"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.change(delete, json!({ name: id }), cx)
                        })),
                )
        });
        let rows: Vec<_> = rows.collect();
        Some(
            v_flex()
                .w_full()
                .gap_1()
                .child(ui::Divider::horizontal())
                .child(Label::new("Images and Scans"))
                .children(is_hidden.then(|| {
                    small("They are switched off in the View menu.".into()).color(Color::Muted)
                }))
                .children(rows)
                .into_any_element(),
        )
    }
}

/// A small cross in space where a scanned point was picked.
pub fn cross_around(point: Vector, size: f32) -> Vec<Segment> {
    let axes = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    axes.map(|axis| Segment {
        start: add(point, scaled(axis, -size)),
        end: add(point, scaled(axis, size)),
    })
    .to_vec()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// One red pixel beside a blue one.
    pub fn two_pixels() -> Vec<u8> {
        let mut image = image::RgbaImage::new(2, 1);
        image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        image.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        let mut file = std::io::Cursor::new(Vec::new());
        image.write_to(&mut file, image::ImageFormat::Png).unwrap();
        file.into_inner()
    }

    fn near(one: Vector, other: Vector) -> bool {
        one.iter()
            .zip(other)
            .all(|(one, other)| (one - other).abs() < 0.01)
    }

    #[test]
    fn test_images_lie_where_the_engine_has_them() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("image.png");
        std::fs::write(&file, two_pixels()).unwrap();
        let read = |change: serde_json::Value| {
            let mut design = json!({
                "id": 3, "name": "Decal1", "file": file, "opacity": 1, "width": 8, "height": 4,
                "center": [15, 5], "angle": 15f32.to_radians(), "plane": {
                    "origin": [40, 0, 0], "x_dir": [0, 1, 0], "y_dir": [0, 0, 1],
                },
            });
            for (name, value) in change.as_object().unwrap() {
                design[name] = value.clone();
            }
            serde_json::from_value::<DesignImage>(design)
                .unwrap()
                .read()
        };
        // These corners come from a frame that SolidCraft drew around the image.
        let picture = read(json!({}));
        let [low, right, _, high] = picture.corners.unwrap();
        assert!(near(low, [40., 11.65, 2.03]), "{low:?}");
        assert!(near(right, [40., 19.38, 4.1]), "{right:?}");
        assert!(near(high, [40., 10.62, 5.9]), "{high:?}");
        let turned = read(json!({ "flip": true }));
        assert!(near(turned.corners.unwrap()[1], low));
        assert!(read(json!({ "plane": null })).corners.is_none());
        let frame = json!([[0, 0, 7], [8, 0, 7], [0, 4, 7]]);
        let framed = read(json!({ "plane": null, "frame": frame, "flip": true }));
        let corners = [[8., 0., 7.], [0., 0., 7.], [0., 4., 7.], [8., 4., 7.]];
        assert_eq!(framed.corners, Some(corners));

        let upright = read(json!({ "orientation": 6, "height": null }));
        let pixels = upright.pixels.unwrap();
        assert_eq!((pixels.width, pixels.height), (1, 2));
        let missing = read(json!({ "file": folder.path().join("none.png") }));
        assert!(missing.pixels.is_none());
    }

    #[test]
    fn test_scans_keep_their_colors_and_place() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("scan.points");
        let mut content = POINTS_MAGIC.to_vec();
        content.extend(2u64.to_le_bytes());
        content.extend(1u64.to_le_bytes());
        for number in [0f32, 0., 0., 0., 0., 10.] {
            content.extend(number.to_le_bytes());
        }
        content.extend([255, 0, 0, 0, 255, 0]);
        std::fs::write(&file, &content).unwrap();
        let design = json!({
            "id": 4, "name": "scan", "file": file, "origin": [1, 2, 3], "point_size": 2,
            "transform": [[1, 0, 0, 0], [0, 1, 0, 0], [0, 0, 1, 0], [9, 8, 7, 1]],
        });
        let read = |design: &serde_json::Value| {
            let cloud: DesignCloud = serde_json::from_value(design.clone()).unwrap();
            cloud.read()
        };
        let cloud = read(&design);
        let points = cloud.points.clone().unwrap();
        assert_eq!(points.points[1].color, [0, 255, 0, 255]);
        assert_eq!(cloud.placement.origin, [10., 10., 10.]);
        assert_eq!(cloud.corners().last(), Some([10., 10., 20.]));
        assert!(Arc::ptr_eq(&points, &read(&design).points.unwrap()));

        let mut by_height = design;
        by_height["color_by"] = json!("height");
        by_height["height_range"] = json!([10, 20]);
        let points = read(&by_height).points.unwrap();
        assert_eq!(points.points[0].color, [0, 0, 255, 255]);
        assert_eq!(points.points[1].color, [255, 0, 0, 255]);

        std::fs::write(&file, &content[..30]).unwrap();
        drop((cloud, points));
        by_height["color_by"] = json!("single");
        assert!(read(&by_height).points.is_none());
    }
}
