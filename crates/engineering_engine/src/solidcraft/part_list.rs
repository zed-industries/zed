//! What the designs of a project are made of.

use super::*;

/// How the engine tells that a body has no material.
pub const NO_MATERIAL: &str = "Default";
/// The component that is the design itself.
const ROOT: u64 = 0;

/// One kind of part in a design.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsedPart {
    pub name: String,
    pub part_number: String,
    pub description: String,
    pub material: String,
    pub finish: String,
    pub count: usize,
    /// In grams. A guess if there is no material.
    pub mass: Option<f64>,
}

/// The parts of one design. The engine shows a linked file as one part, so what
/// is inside of it has to be read from that file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignParts {
    pub parts: Vec<UsedPart>,
    /// The files that the design links to, and how often each is placed.
    pub links: Vec<(PathBuf, usize)>,
    pub missing: Vec<String>,
}

/// Reads one design after another in one process. It never saves.
pub struct PartReader {
    engine: SolidCraft,
    connection: Connection,
}

#[derive(Deserialize)]
struct Tree {
    components: Vec<Branch>,
}

#[derive(Deserialize)]
struct Branch {
    id: u64,
    bodies: Vec<String>,
    children: Vec<Child>,
}

#[derive(Deserialize)]
struct Child {
    component: u64,
}

#[derive(Deserialize)]
struct Links {
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Link {
    component: u64,
    name: String,
    file: Option<PathBuf>,
    found: Option<bool>,
}

#[derive(Deserialize)]
struct Gathered {
    components: Vec<GatheredBody>,
}

#[derive(Deserialize)]
struct GatheredBody {
    component: u64,
}

#[derive(Deserialize)]
struct Rows {
    rows: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    components: Vec<u64>,
    count: usize,
    definition: String,
    #[serde(default)]
    part_number: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    material: Option<String>,
    #[serde(default)]
    finish: Option<String>,
    mass_g: Option<f64>,
}

impl Tree {
    /// How often each component is in the design. Does not look into those that
    /// are links.
    fn counts(&self, links: &[Link]) -> HashMap<u64, usize> {
        let mut counts = HashMap::new();
        let mut open = vec![ROOT];
        while let Some(id) = open.pop() {
            *counts.entry(id).or_default() += 1;
            if links.iter().any(|link| link.component == id) {
                continue;
            }
            let branch = self.components.iter().find(|branch| branch.id == id);
            let children = branch.into_iter().flat_map(|branch| &branch.children);
            open.extend(children.map(|child| child.component));
        }
        counts
    }
}

impl PartReader {
    pub async fn start(project_folder: &Path, executor: &BackgroundExecutor) -> Result<Self> {
        // The name only tells in which folder the engine may read.
        let engine = SolidCraft::locate(project_folder.join("parts.sc"));
        let connection = engine.connect(executor)?;
        mcp::handshake(&connection).await?;
        Ok(Self { engine, connection })
    }

    async fn ask<T: serde::de::DeserializeOwned>(
        &self,
        command: &str,
        parameters: Value,
    ) -> Result<T> {
        let reply = self.engine.execute(&self.connection, command, parameters);
        Ok(serde_json::from_str(&reply.await?)?)
    }

    pub async fn read(&self, file: &Path) -> Result<DesignParts> {
        self.engine
            .tool(&self.connection, "open", json!({ "path": file }))
            .await?;
        let tree: Tree = self.ask("component.list", json!({})).await?;
        let Links { links } = self.ask("component.links", json!({})).await?;
        let counts = tree.counts(&links);

        // Bodies in no component are parts too, but the engine lists only
        // components. This changes the open copy, not the file.
        let root = tree.components.iter().find(|branch| branch.id == ROOT);
        let loose = root.map_or(&[][..], |root| &root.bodies);
        let mut gathered = Vec::new();
        if !loose.is_empty() {
            let made: Gathered = self
                .ask("component.from_bodies", json!({ "bodies": loose }))
                .await?;
            gathered.extend(made.components.into_iter().map(|made| made.component));
        }

        let query = json!({ "mass": true, "levels": "flat", "group_by": ["definition"] });
        let Rows { rows } = self.ask("assembly.bom", query).await?;
        let is_link = |id: &u64| links.iter().any(|link| link.component == *id);
        let design_name = file.file_stem().unwrap_or_default().to_string_lossy();
        let mut found = DesignParts::default();
        for row in rows {
            let is_gathered = row.components.iter().any(|id| gathered.contains(id));
            let is_own = |id: &u64| counts.contains_key(id) && !is_link(id);
            if !is_gathered && !row.components.iter().any(is_own) {
                continue;
            }
            let material = row.material.filter(|material| material != NO_MATERIAL);
            found.parts.push(UsedPart {
                // The name of a single body says less than that of its file.
                name: if is_gathered && gathered.len() == 1 {
                    design_name.to_string()
                } else {
                    row.definition
                },
                part_number: row.part_number,
                description: row.description,
                material: material.unwrap_or_default(),
                finish: row.finish.unwrap_or_default(),
                count: row.count,
                mass: row.mass_g,
            });
        }
        for link in links {
            let Some(count) = counts.get(&link.component) else {
                continue;
            };
            match link.file {
                Some(file) if link.found != Some(false) => found.links.push((file, *count)),
                _ => found.missing.push(link.name),
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_counts_through_components_but_not_into_links() {
        let branch = |id, children: &[u64]| Branch {
            id,
            bodies: Vec::new(),
            children: children
                .iter()
                .map(|component| Child {
                    component: *component,
                })
                .collect(),
        };
        // Two carts with four wheels each, and a linked motor with a screw.
        let tree = Tree {
            components: vec![
                branch(0, &[1, 1, 3]),
                branch(1, &[2, 2, 2, 2]),
                branch(2, &[]),
                branch(3, &[4]),
                branch(4, &[]),
            ],
        };
        let links = [Link {
            component: 3,
            name: "motor".into(),
            file: None,
            found: None,
        }];
        let counts = tree.counts(&links);
        assert_eq!(counts[&2], 8);
        assert_eq!(counts[&3], 1);
        assert!(!counts.contains_key(&4));
    }
}
