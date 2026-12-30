//! Materials with their properties, which a design keeps for itself.

use anyhow::{Context as _, Result, anyhow, ensure};
use engineering_materials::{Category, Material, OWN_VALUE, Property};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Requests, execute};

/// Where the arguments of a command hold the properties of the material that
/// they name, for a design that does not have it yet.
pub const MATERIAL_DEFINITION: &str = "zee_material";

/// Describes a material as the engine keeps it, in SI units. It has no place
/// for the highest temperature and the electrical resistivity.
pub fn material_definition(material: &Material) -> Result<Value> {
    let name = &material.name;
    let density = material
        .value(Property::Density)
        .with_context(|| format!("{name} has no density yet. Add it in the Material Library."))?;
    let mut properties = vec![(
        Property::Density,
        json!({ "kind": "density", "kg_m3": density }),
    )];
    let stiffness = material.value(Property::YoungModulus);
    let ratio = material.value(Property::PoissonRatio);
    // The engine takes these two only together, and calls for a ratio below
    // that of a material that keeps its volume.
    if let (Some(stiffness), Some(ratio)) = (stiffness, ratio.filter(|ratio| *ratio < 0.5)) {
        let model = json!({
            "symmetry": "isotropic",
            "young_modulus_pa": stiffness * 1e9,
            "poisson_ratio": ratio,
        });
        let data = json!({ "kind": "elasticity", "model": model });
        properties.push((Property::YoungModulus, data));
    }
    for (property, kind) in [
        (Property::YieldStrength, "yield_strength"),
        (Property::TensileStrength, "tensile_strength"),
    ] {
        if let Some(value) = material.value(property) {
            properties.push((property, json!({ "kind": kind, "pa": value * 1e6 })));
        }
    }
    if let Some(value) = material.value(Property::Conductivity) {
        let data = json!({
            "kind": "thermal_conductivity",
            "w_m_k": [value, value, value],
            "axes": "material123",
        });
        properties.push((Property::Conductivity, data));
    }
    if let Some(value) = material.value(Property::SpecificHeat) {
        let data = json!({ "kind": "specific_heat", "j_kg_k": value });
        properties.push((Property::SpecificHeat, data));
    }
    if let Some(value) = material.value(Property::Expansion) {
        let value = value * 1e-6;
        let data = json!({
            "kind": "thermal_expansion",
            "per_k": [value, value, value],
            "axes": "material123",
        });
        properties.push((Property::Expansion, data));
    }

    let sources = material.sources();
    let properties = properties.into_iter().filter_map(|(property, data)| {
        let source = material.source(property)?;
        let index = sources.iter().position(|other| other == source)?;
        Some(json!({ "data": data, "source_id": format!("s{index}") }))
    });
    let properties: Vec<_> = properties.collect();
    let sources = sources.iter().enumerate().map(|(index, source)| {
        let kind = if source.title == OWN_VALUE {
            "user_supplied"
        } else {
            "public_reference"
        };
        let mut described = json!({
            "id": format!("s{index}"),
            "title": source.title,
            "kind": kind,
        });
        if !source.license.is_empty() {
            described["license"] = json!(source.license);
        }
        if !source.reference.is_empty() {
            described["reference"] = json!(source.reference);
        }
        described
    });
    let family = match material.category {
        Category::Metal => "metal",
        Category::Plastic => "polymer",
        Category::Electronics | Category::Other => "other",
    };
    let mut definition = json!({
        "name": name,
        "density_g_cm3": density / 1e3,
        "physical_card": {
            "schema_version": 1,
            "designation": name,
            "family": family,
            "sources": sources.collect::<Vec<_>>(),
            "properties": properties,
        },
    });
    if let Some(color) = &material.color {
        definition["color"] = json!(color);
    }
    Ok(definition)
}

/// Makes sure that the design has the material as it is described, and returns
/// the name that the design knows it by.
pub(super) async fn provide_material(requests: &Requests, definition: Value) -> Result<Value> {
    #[derive(Deserialize)]
    struct Listed {
        materials: Vec<ListedMaterial>,
    }
    #[derive(Deserialize)]
    struct ListedMaterial {
        name: String,
        #[serde(default)]
        user: bool,
    }

    let run = async |command: &str, parameters: Value| {
        execute(requests, command, parameters).await?.into_result()
    };
    let name = definition["name"]
        .as_str()
        .context("the material has no name")?;
    let listed: Listed = serde_json::from_str(&run("material.list", json!({})).await?)?;
    let same = |listed: &&ListedMaterial| listed.name.to_lowercase() == name.to_lowercase();
    let Some(existing) = listed.materials.iter().find(same) else {
        run("material.create", definition.clone()).await?;
        return Ok(definition["name"].clone());
    };
    ensure!(
        existing.user,
        "The CAD engine has a material of its own named {}. Give yours another name.",
        existing.name
    );
    let inspected = run("material.inspect", json!({ "material": existing.name })).await?;
    let inspected: Value = serde_json::from_str(&inspected)?;
    if !is_as_described(&inspected, &definition) {
        let mut edit = definition.clone();
        let fields = edit
            .as_object_mut()
            .ok_or_else(|| anyhow!("the material is not described"))?;
        fields.insert("material".into(), json!(existing.name));
        run("material.edit", edit).await?;
        return Ok(definition["name"].clone());
    }
    Ok(json!(existing.name))
}

fn is_as_described(existing: &Value, definition: &Value) -> bool {
    let data = |material: &Value| -> Vec<Value> {
        let properties = material["physical_card"]["properties"].as_array();
        let properties = properties.into_iter().flatten();
        properties
            .map(|property| property["data"].clone())
            .collect()
    };
    let (existing, wanted) = (data(existing), data(definition));
    existing.len() == wanted.len() && wanted.iter().all(|wanted| existing.contains(wanted))
}
