//! The materials that all engineering tools share: a library with the source
//! of every value, and the materials that a person defines. A value that is
//! not known is absent, and never guessed.

use std::{
    collections::BTreeMap,
    io::{ErrorKind, Write as _},
    path::Path,
};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const LIBRARY: &str = include_str!("library.json");
/// Where the settings folder keeps the materials of a person.
pub const OWN_MATERIALS_FILE: &str = "materials.json";
/// The source of a value that a person typed.
pub const OWN_VALUE: &str = "Entered by hand";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Property {
    Density,
    YoungModulus,
    PoissonRatio,
    YieldStrength,
    TensileStrength,
    Conductivity,
    SpecificHeat,
    Expansion,
    MaxTemperature,
    Resistivity,
}

impl Property {
    pub const ALL: [Self; 10] = [
        Self::Density,
        Self::YoungModulus,
        Self::PoissonRatio,
        Self::YieldStrength,
        Self::TensileStrength,
        Self::Conductivity,
        Self::SpecificHeat,
        Self::Expansion,
        Self::MaxTemperature,
        Self::Resistivity,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Density => "Density",
            Self::YoungModulus => "Stiffness (Young's Modulus)",
            Self::PoissonRatio => "Poisson's Ratio",
            Self::YieldStrength => "Yield Strength",
            Self::TensileStrength => "Tensile Strength",
            Self::Conductivity => "Thermal Conductivity",
            Self::SpecificHeat => "Heat Capacity",
            Self::Expansion => "Thermal Expansion",
            Self::MaxTemperature => "Highest Temperature",
            Self::Resistivity => "Electrical Resistivity",
        }
    }

    /// The unit that values are kept, shown, and typed in.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Density => "kg/m³",
            Self::YoungModulus => "GPa",
            Self::PoissonRatio => "",
            Self::YieldStrength | Self::TensileStrength => "MPa",
            Self::Conductivity => "W/(m·K)",
            Self::SpecificHeat => "J/(kg·K)",
            Self::Expansion => "µm/(m·K)",
            Self::MaxTemperature => "°C",
            Self::Resistivity => "Ω·m",
        }
    }

    /// What a value can be at all, wide enough for any real material. It is
    /// there to catch a value typed in another unit.
    fn range(self) -> (f64, f64) {
        match self {
            Self::Density => (0.1, 25_000.),
            Self::YoungModulus => (1e-6, 1_300.),
            Self::PoissonRatio => (-0.99, 0.5),
            Self::YieldStrength | Self::TensileStrength => (1e-3, 100_000.),
            Self::Conductivity => (1e-3, 6_000.),
            Self::SpecificHeat => (10., 15_000.),
            Self::Expansion => (-100., 1_000.),
            Self::MaxTemperature => (-270., 4_500.),
            Self::Resistivity => (1e-9, 1e22),
        }
    }

    /// Reads what a person typed. Nothing means that the value is not known.
    pub fn parse(self, text: &str) -> Result<Option<f64>> {
        let text = text.trim();
        let text = text.strip_suffix(self.unit()).unwrap_or(text).trim();
        if text.is_empty() {
            return Ok(None);
        }
        // Many keyboards and languages write a comma.
        let value: f64 = text
            .replace(',', ".")
            .parse()
            .with_context(|| format!("“{text}” is not a number."))?;
        self.check(value)?;
        Ok(Some(value))
    }

    fn check(self, value: f64) -> Result<()> {
        let (least, most) = self.range();
        ensure!(
            (least..=most).contains(&value),
            "{} has to be from {} to {}.",
            self.title(),
            self.shown(least),
            self.shown(most)
        );
        Ok(())
    }

    /// The number as text, without its unit.
    pub fn number(self, value: f64) -> String {
        if value != 0. && !(1e-3..1e7).contains(&value.abs()) {
            return format!("{value:e}");
        }
        value.to_string()
    }

    pub fn shown(self, value: f64) -> String {
        format!("{} {}", self.number(value), self.unit())
            .trim_end()
            .to_owned()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Metal,
    Plastic,
    Electronics,
    #[default]
    Other,
}

impl Category {
    pub const ALL: [Self; 4] = [Self::Metal, Self::Plastic, Self::Electronics, Self::Other];

    pub fn title(self) -> &'static str {
        match self {
            Self::Metal => "Metals",
            Self::Plastic => "Plastics",
            Self::Electronics => "Electronics",
            Self::Other => "Other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub license: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Given {
    value: f64,
    /// Where in the sources of the material it comes from.
    source: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Material {
    pub name: String,
    #[serde(default)]
    pub category: Category,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// As “#rrggbb”.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    sources: Vec<Source>,
    #[serde(default)]
    values: BTreeMap<Property, Given>,
}

impl Material {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            category: Category::default(),
            note: String::new(),
            color: None,
            sources: Vec::new(),
            values: BTreeMap::new(),
        }
    }

    pub fn value(&self, property: Property) -> Option<f64> {
        Some(self.values.get(&property)?.value)
    }

    pub fn source(&self, property: Property) -> Option<&Source> {
        self.sources.get(self.values.get(&property)?.source)
    }

    /// The sources in use.
    pub fn sources(&self) -> &[Source] {
        &self.sources
    }

    /// Sets a value that a person gives, or makes it unknown.
    pub fn set(&mut self, property: Property, value: Option<f64>) -> Result<()> {
        if value == self.value(property) {
            return Ok(());
        }
        let mut changed = self.clone();
        match value {
            Some(value) => {
                let known = |source: &Source| source.title == OWN_VALUE;
                let source = changed.sources.iter().position(known).unwrap_or_else(|| {
                    changed.sources.push(Source {
                        title: OWN_VALUE.into(),
                        reference: String::new(),
                        license: String::new(),
                    });
                    changed.sources.len() - 1
                });
                changed.values.insert(property, Given { value, source });
            }
            None => {
                changed.values.remove(&property);
            }
        }
        changed.check()?;
        changed.drop_unused_sources();
        *self = changed;
        Ok(())
    }

    fn drop_unused_sources(&mut self) {
        let sources = std::mem::take(&mut self.sources);
        for (index, source) in sources.into_iter().enumerate() {
            let place = self.sources.len();
            let mut is_used = false;
            for given in self.values.values_mut() {
                // Those done before have a place below this index already.
                if given.source == index {
                    given.source = place;
                    is_used = true;
                }
            }
            if is_used {
                self.sources.push(source);
            }
        }
    }

    fn check(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty(), "A material needs a name.");
        for (property, given) in &self.values {
            property.check(given.value)?;
            ensure!(
                given.source < self.sources.len(),
                "{} of {} has no source.",
                property.title(),
                self.name
            );
        }
        let yields = self.value(Property::YieldStrength);
        let breaks = self.value(Property::TensileStrength);
        if let (Some(yields), Some(breaks)) = (yields, breaks) {
            ensure!(
                yields <= breaks,
                "The yield strength cannot be above the tensile strength."
            );
        }
        Ok(())
    }

    /// Whether a search for this text finds the material.
    pub fn matches(&self, search: &str) -> bool {
        let text = format!("{} {} {}", self.name, self.category.title(), self.note).to_lowercase();
        let search = search.to_lowercase();
        search.split_whitespace().all(|word| text.contains(word))
    }

    pub fn summary(&self) -> String {
        let shown = [
            Property::Density,
            Property::YoungModulus,
            Property::Conductivity,
        ]
        .into_iter()
        .filter_map(|property| Some(property.shown(self.value(property)?)));
        let shown: Vec<_> = shown.collect();
        if shown.is_empty() {
            return "No values yet".into();
        }
        shown.join(" · ")
    }
}

/// Two materials with one name could not be told apart in a design, and an
/// engine may not tell capitals from small letters.
fn is_same_name(one: &str, other: &str) -> bool {
    one.trim().to_lowercase() == other.trim().to_lowercase()
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    materials: Vec<Material>,
}

/// All materials: those that come with the program, and those of a person.
#[derive(Clone, Debug, Default)]
pub struct Library {
    supplied: Vec<Material>,
    own: Vec<Material>,
}

impl Library {
    /// Only what comes with the program.
    pub fn supplied_only() -> Result<Self> {
        let file: File = serde_json::from_str(LIBRARY)?;
        Ok(Self {
            supplied: file.materials,
            own: Vec::new(),
        })
    }

    /// Reads the materials of a person from their file, which may not exist yet.
    pub fn read(path: &Path) -> Result<Self> {
        let mut library = Self::supplied_only()?;
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(library),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        let file: File = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a list of materials", path.display()))?;
        for material in file.materials {
            material
                .check()
                .and_then(|()| library.check_name(&material.name, None))
                .with_context(|| format!("“{}” in {}", material.name, path.display()))?;
            library.own.push(material);
        }
        Ok(library)
    }

    /// Writes the materials of a person. The file is whole at any time.
    pub fn write(&self, path: &Path) -> Result<()> {
        let folder = path.parent().context("the file has no folder")?;
        std::fs::create_dir_all(folder)?;
        let mut text = serde_json::to_string_pretty(&File {
            materials: self.own.clone(),
        })?;
        text.push('\n');
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        file.write_all(text.as_bytes())?;
        file.persist(path)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(())
    }

    pub fn own(&self) -> &[Material] {
        &self.own
    }

    pub fn supplied(&self) -> &[Material] {
        &self.supplied
    }

    /// Those of a person come first.
    pub fn all(&self) -> impl Iterator<Item = &Material> {
        self.own.iter().chain(&self.supplied)
    }

    pub fn find(&self, name: &str) -> Option<&Material> {
        self.all()
            .find(|material| is_same_name(&material.name, name))
    }

    pub fn is_own(&self, name: &str) -> bool {
        self.own.iter().any(|own| is_same_name(&own.name, name))
    }

    fn check_name(&self, name: &str, renamed: Option<&str>) -> Result<()> {
        ensure!(!name.trim().is_empty(), "A material needs a name.");
        let is_taken = self
            .find(name)
            .is_some_and(|other| renamed.is_none_or(|renamed| !is_same_name(&other.name, renamed)));
        ensure!(!is_taken, "There is already a material named {name}.");
        Ok(())
    }

    /// A name that is not taken, close to the wanted one.
    fn free_name(&self, wanted: &str) -> String {
        if self.find(wanted).is_none() {
            return wanted.to_owned();
        }
        let mut number = 2;
        loop {
            let name = format!("{wanted} {number}");
            if self.find(&name).is_none() {
                return name;
            }
            number += 1;
        }
    }

    /// Adds an empty material, or a copy of another one, and returns its name.
    pub fn add(&mut self, copied: Option<&str>) -> Result<String> {
        let mut material = match copied {
            Some(name) => {
                let original = self.find(name);
                let original = original.with_context(|| format!("{name} is gone."))?;
                let mut copy = original.clone();
                copy.name = format!("{} (own)", original.name.trim_end_matches(" (own)"));
                copy
            }
            None => Material::new("New Material"),
        };
        material.name = self.free_name(&material.name);
        let name = material.name.clone();
        self.own.push(material);
        Ok(name)
    }

    /// Changes a material of a person. Nothing changes if the result is wrong.
    pub fn edit(
        &mut self,
        name: &str,
        edit: impl FnOnce(&mut Material) -> Result<()>,
    ) -> Result<()> {
        let index = self
            .own
            .iter()
            .position(|own| is_same_name(&own.name, name));
        let Some(index) = index else {
            bail!("Only your own materials can be changed. Duplicate {name} first.");
        };
        let mut changed = self.own.get(index).context("the material is gone")?.clone();
        edit(&mut changed)?;
        changed.name = changed.name.trim().to_owned();
        self.check_name(&changed.name, Some(name))?;
        changed.check()?;
        if let Some(own) = self.own.get_mut(index) {
            *own = changed;
        }
        Ok(())
    }

    pub fn remove(&mut self, name: &str) {
        self.own.retain(|own| !is_same_name(&own.name, name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_every_supplied_value_is_possible_and_has_a_source() {
        let library = Library::supplied_only().unwrap();
        assert!(library.supplied().len() > 30);
        for material in library.supplied() {
            material.check().unwrap();
            assert!(
                library
                    .check_name(&material.name, Some(&material.name))
                    .is_ok()
            );
            let same = |other: &&Material| is_same_name(&other.name, &material.name);
            assert_eq!(library.all().filter(same).count(), 1, "{}", material.name);
            // Without it, no engine could tell the mass of a part.
            assert!(material.value(Property::Density).is_some());
            for source in material.sources() {
                assert!(!source.title.is_empty());
            }
        }
        let steel = library.find("stainless steel 304").unwrap();
        assert_eq!(steel.value(Property::Conductivity), Some(15.));
        assert_eq!(steel.value(Property::Resistivity), None);
    }

    #[test]
    fn test_own_materials_are_kept_in_a_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("zee/materials.json");
        let mut library = Library::read(&path).unwrap();
        let name = library.add(None).unwrap();
        library
            .edit(&name, |material| {
                material.name = " Printed PETG ".into();
                material.category = Category::Plastic;
                material.set(Property::Density, Property::Density.parse("1270")?)?;
                material.set(Property::Conductivity, Property::Conductivity.parse("0,2")?)
            })
            .unwrap();
        library.write(&path).unwrap();

        let library = Library::read(&path).unwrap();
        let own = library.find("printed petg").unwrap();
        assert!(library.is_own("Printed PETG"));
        assert_eq!(own.value(Property::Conductivity), Some(0.2));
        assert_eq!(own.source(Property::Density).unwrap().title, OWN_VALUE);
        assert_eq!(own.value(Property::YoungModulus), None);
        assert_eq!(own.summary(), "1270 kg/m³ · 0.2 W/(m·K)");

        std::fs::write(&path, "{ not json").unwrap();
        assert!(Library::read(&path).is_err());
    }

    #[test]
    fn test_copies_keep_the_sources_of_what_is_not_changed() {
        let mut library = Library::supplied_only().unwrap();
        let original = library.find("FR-4 Laminate").unwrap().clone();
        assert_eq!(original.sources().len(), 2);
        let name = library.add(Some("FR-4 Laminate")).unwrap();
        assert_eq!(name, "FR-4 Laminate (own)");
        library
            .edit(&name, |copy| copy.set(Property::Density, Some(1850.)))
            .unwrap();
        let copy = library.find(&name).unwrap();
        assert_eq!(copy.sources().len(), 2);
        assert_eq!(copy.source(Property::Density).unwrap().title, OWN_VALUE);
        assert_eq!(
            copy.source(Property::Conductivity),
            original.source(Property::Conductivity)
        );
        assert_eq!(library.add(Some(&name)).unwrap(), "FR-4 Laminate (own) 2");
        library.remove(&name);
        assert!(library.find(&name).is_none());
    }

    #[test]
    fn test_refuses_what_no_material_can_be() {
        let mut library = Library::supplied_only().unwrap();
        // This is 7.85 g/cm³, typed in another unit by mistake.
        assert!(Property::Density.parse("0.00785").is_err());
        assert!(Property::PoissonRatio.parse("0.6").is_err());
        assert!(Property::Expansion.parse("many").is_err());
        assert_eq!(Property::Density.parse(" ").unwrap(), None);
        assert_eq!(
            Property::Resistivity.parse("1.7e-8 Ω·m").unwrap(),
            Some(1.7e-8)
        );

        let name = library.add(None).unwrap();
        let mut edit =
            |property, value| library.edit(&name, |material| material.set(property, Some(value)));
        edit(Property::TensileStrength, 300.).unwrap();
        assert!(edit(Property::YieldStrength, 400.).is_err());
        edit(Property::YieldStrength, 200.).unwrap();
        let mut rename = |to: &str| {
            library.edit(&name, |material| {
                material.name = to.into();
                Ok(())
            })
        };
        assert!(rename("steel s235").is_err());
        assert!(rename("  ").is_err());
        assert!(library.edit("Steel S235", |_| Ok(())).is_err());
    }
}
