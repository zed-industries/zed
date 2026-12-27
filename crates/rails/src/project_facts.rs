//! What the Rails project around the file being edited holds — its tables
//! and columns, models, layouts, helpers and config — read once when a dialog
//! opens, so its fields can offer them.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use editor::Editor;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Context, Task, WeakEntity};
use util::ResultExt as _;

/// The seven actions of a resourceful controller.
pub(crate) const RESOURCE_ACTIONS: &[&str] = &[
    "index", "show", "new", "create", "edit", "update", "destroy",
];

/// Where a field's choices come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Fixed(&'static [&'static str]),
    /// The public methods of the file, or the resource actions when it has
    /// none.
    Actions,
    /// The methods a callback, a condition or a handler can name: those the
    /// file defines and those it may inherit.
    Methods,
    /// The columns of the file's model, or of a controller's resource.
    Columns,
    /// What a model's validations can name: its columns, associations and
    /// the attributes the file declares without a column.
    Attributes,
    /// The attributes with a type, which `normalizes` can apply to: the
    /// columns and those the file declares with `attribute`.
    TypedAttributes,
    Tables,
    Models,
    /// The associations the file declares.
    FileAssociations,
    Layouts,
    Helpers,
    StorageServices,
    Databases,
    Mailboxes,
    Partials,
    /// The gems the Gemfile names; only a command's dialog reads them.
    Gems,
    /// The test folders and files; only a command's dialog reads them.
    TestPaths,
    /// The templates that aren't partials or layouts; only a command's dialog
    /// reads them.
    Templates,
    /// What the generators made, by the name `rails destroy` takes; only a
    /// command's dialog reads them.
    Controllers,
    Mailers,
    Jobs,
    Channels,
    Migrations,
    StimulusControllers,
    /// The controllers' class names, with `ApplicationController`; only a
    /// command's dialog reads them.
    ControllerClasses,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Association {
    pub(crate) name: String,
    pub(crate) class: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectFacts {
    /// The table of the file's model, or of a controller's resource.
    table: String,
    public_methods: Vec<String>,
    /// Every method the file defines, public or not.
    file_methods: Vec<String>,
    /// Attributes the file declares that have no column, such as those of
    /// `attr_accessor` or `has_secure_password`.
    virtual_attributes: Vec<String>,
    /// Attributes the file declares with `attribute`.
    typed_attributes: Vec<String>,
    file_associations: Vec<Association>,
    tables: HashMap<String, Vec<String>>,
    column_types: HashMap<String, HashMap<String, String>>,
    models: Vec<String>,
    model_associations: HashMap<String, Vec<Association>>,
    /// Methods a class may inherit: those of the `application_*.rb` base
    /// classes and of the concerns.
    inherited_methods: Vec<String>,
    layouts: Vec<String>,
    helpers: Vec<String>,
    storage_services: Vec<String>,
    databases: Vec<String>,
    mailboxes: Vec<String>,
    partials: Vec<String>,
    /// The gems the Gemfile names.
    gems: Vec<String>,
    /// The test folders and files under `test/`, relative to the project.
    test_paths: Vec<String>,
    /// The templates in `app/views` that aren't partials or layouts, such as
    /// `posts/show`.
    templates: Vec<String>,
    /// What each generator made, by the name `rails destroy` takes, such as
    /// `admin/posts` for the controller in `admin/posts_controller.rb`.
    controllers: Vec<String>,
    mailers: Vec<String>,
    jobs: Vec<String>,
    channels: Vec<String>,
    migrations: Vec<String>,
    stimulus_controllers: Vec<String>,
}

impl ProjectFacts {
    /// Reads the project at `root`, for a command's dialog, in the background.
    pub(crate) fn load_root(root: PathBuf, cx: &App) -> Task<Self> {
        let fs = <dyn Fs>::global(cx);
        cx.background_spawn(async move {
            let mut facts = Self::default();
            facts.read_project(&fs, &root).await;
            facts.read_commands(&fs, &root).await;
            facts
        })
    }

    /// Loads the facts of the project at `root` into a dialog, which redraws
    /// once they're read.
    pub(crate) fn load_root_into<T: 'static>(
        root: PathBuf,
        cx: &mut Context<T>,
        set: impl FnOnce(&mut T, ProjectFacts) + 'static,
    ) -> Task<()> {
        let facts = Self::load_root(root, cx);
        cx.spawn(async move |this, cx| {
            let facts = facts.await;
            this.update(cx, |this, cx| {
                set(this, facts);
                cx.notify();
            })
            .log_err();
        })
    }

    /// Reads what only the commands offer: gems, tests and templates.
    async fn read_commands(&mut self, fs: &Arc<dyn Fs>, root: &Path) {
        let lockfile = fs
            .load(&root.join("Gemfile.lock"))
            .await
            .ok()
            .unwrap_or_default();
        self.gems = crate::command_picker::parse_lockfile_dependencies(&lockfile);
        let test_files = files(fs, &root.join("test"))
            .await
            .into_iter()
            .map(|(_, relative)| relative)
            .collect::<Vec<_>>();
        self.test_paths = test_paths(&test_files);
        for (_, relative) in files(fs, &root.join("app/views")).await {
            if let Some(template) = template_name(&relative) {
                self.templates.push(template);
            }
        }
        let named = |directory: &'static str, suffix: &'static str| {
            let fs = fs.clone();
            let directory = root.join(directory);
            async move {
                files(&fs, &directory)
                    .await
                    .into_iter()
                    .filter_map(|(_, relative)| generated_name(&relative, suffix))
                    .collect::<Vec<_>>()
            }
        };
        self.controllers = named("app/controllers", "_controller.rb").await;
        self.mailers = named("app/mailers", "_mailer.rb").await;
        self.jobs = named("app/jobs", "_job.rb").await;
        self.channels = named("app/channels", "_channel.rb").await;
        self.stimulus_controllers = named("app/javascript/controllers", "_controller.js").await;
        self.migrations = files(fs, &root.join("db/migrate"))
            .await
            .into_iter()
            .filter_map(|(_, relative)| migration_name(&relative))
            .collect();
        for list in [
            &mut self.gems,
            &mut self.templates,
            &mut self.controllers,
            &mut self.mailers,
            &mut self.jobs,
            &mut self.channels,
            &mut self.migrations,
            &mut self.stimulus_controllers,
        ] {
            list.sort();
            list.dedup();
        }
    }
    /// Reads the project around the file `editor` shows, in the background.
    pub(crate) fn load(editor: &WeakEntity<Editor>, cx: &App) -> Task<Self> {
        let Some(buffer) = editor
            .upgrade()
            .and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton())
        else {
            return Task::ready(Self::default());
        };
        let buffer = buffer.read(cx);
        let text = buffer.text();
        let path = buffer
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx));
        let fs = <dyn Fs>::global(cx);
        cx.background_spawn(async move {
            let mut facts = Self::of_file(&text);
            if let Some(path) = path
                && let Some(root) = rails_root(&fs, &path).await
            {
                facts.read_project(&fs, &root).await;
            }
            facts
        })
    }

    /// Loads the facts into a dialog, which redraws once they're read.
    pub(crate) fn load_into<T: 'static>(
        editor: &WeakEntity<Editor>,
        cx: &mut Context<T>,
        set: impl FnOnce(&mut T, ProjectFacts) + 'static,
    ) -> Task<()> {
        let facts = Self::load(editor, cx);
        cx.spawn(async move |this, cx| {
            let facts = facts.await;
            this.update(cx, |this, cx| {
                set(this, facts);
                cx.notify();
            })
            .log_err();
        })
    }

    fn of_file(text: &str) -> Self {
        let class = file_class(text).unwrap_or_default();
        let table = explicit_table_name(text).unwrap_or_else(|| table_for_class(&class));
        Self {
            public_methods: public_methods(text),
            file_methods: defined_methods(text),
            virtual_attributes: virtual_attributes(text),
            typed_attributes: typed_attributes(text),
            file_associations: associations(text),
            table,
            ..Self::default()
        }
    }

    async fn read_project(&mut self, fs: &Arc<dyn Fs>, root: &Path) {
        let load = |path: &str| {
            let path = root.join(path);
            let fs = fs.clone();
            async move { fs.load(&path).await.ok().unwrap_or_default() }
        };
        let schema = load("db/schema.rb").await;
        self.tables = schema_tables(&schema);
        self.column_types = schema_column_types(&schema);
        self.storage_services = yaml_top_keys(&load("config/storage.yml").await);
        self.databases = database_names(&load("config/database.yml").await);

        for (path, relative) in files(fs, &root.join("app/models")).await {
            let Some(name) = relative.strip_suffix(".rb") else {
                continue;
            };
            let text = fs.load(&path).await.ok().unwrap_or_default();
            if name.starts_with("concerns/") || name == "application_record" {
                self.inherited_methods.extend(defined_methods(&text));
                continue;
            }
            let class = camelize(name);
            self.model_associations
                .insert(class.clone(), associations(&text));
            self.models.push(class);
        }
        for (path, relative) in files(fs, &root.join("app")).await {
            let is_base = Path::new(&relative)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("application_") && name.ends_with(".rb"));
            if (is_base || relative.contains("/concerns/")) && !relative.starts_with("models/") {
                let text = fs.load(&path).await.ok().unwrap_or_default();
                self.inherited_methods.extend(defined_methods(&text));
            }
        }
        for (_, relative) in files(fs, &root.join("app/views")).await {
            if let Some(layout) = relative.strip_prefix("layouts/") {
                let name = layout.split('.').next().unwrap_or_default();
                if !name.is_empty() && !name.contains('/') && !name.starts_with('_') {
                    self.layouts.push(name.to_string());
                }
            } else if let Some(partial) = partial_name(&relative) {
                self.partials.push(partial);
            }
        }
        for (_, relative) in files(fs, &root.join("app/helpers")).await {
            if let Some(helper) = relative.strip_suffix("_helper.rb")
                && helper != "application"
            {
                self.helpers.push(helper.to_string());
            }
        }
        for (_, relative) in files(fs, &root.join("app/mailboxes")).await {
            if let Some(mailbox) = relative.strip_suffix("_mailbox.rb")
                && mailbox != "application"
            {
                self.mailboxes.push(mailbox.to_string());
            }
        }
        for list in [
            &mut self.models,
            &mut self.layouts,
            &mut self.helpers,
            &mut self.mailboxes,
            &mut self.partials,
            &mut self.inherited_methods,
        ] {
            list.sort();
            list.dedup();
        }
    }

    /// The items `source` offers.
    pub(crate) fn items(&self, source: Source) -> Vec<String> {
        let owned = |items: &[String]| items.to_vec();
        match source {
            Source::Fixed(items) => items.iter().map(|item| item.to_string()).collect(),
            Source::Actions if self.public_methods.is_empty() => RESOURCE_ACTIONS
                .iter()
                .map(|action| action.to_string())
                .collect(),
            Source::Actions => owned(&self.public_methods),
            Source::Methods => {
                let mut methods = self
                    .file_methods
                    .iter()
                    .filter(|method| !method.starts_with("self."))
                    .cloned()
                    .collect::<Vec<_>>();
                for method in &self.inherited_methods {
                    if !methods.contains(method) {
                        methods.push(method.clone());
                    }
                }
                methods
            }
            Source::Columns => self.columns().to_vec(),
            Source::Attributes => {
                let mut attributes = self.columns().to_vec();
                for name in self
                    .file_associations
                    .iter()
                    .map(|association| &association.name)
                    .chain(&self.virtual_attributes)
                {
                    if !attributes.contains(name) {
                        attributes.push(name.clone());
                    }
                }
                attributes
            }
            Source::TypedAttributes => {
                let mut attributes = self.columns().to_vec();
                for name in &self.typed_attributes {
                    if !attributes.contains(name) {
                        attributes.push(name.clone());
                    }
                }
                attributes
            }
            Source::Tables => {
                let mut tables = self.tables.keys().cloned().collect::<Vec<_>>();
                tables.sort();
                tables
            }
            Source::Models => owned(&self.models),
            Source::FileAssociations => self
                .file_associations
                .iter()
                .map(|association| association.name.clone())
                .collect(),
            Source::Layouts => owned(&self.layouts),
            Source::Helpers => owned(&self.helpers),
            Source::StorageServices => owned(&self.storage_services),
            Source::Databases => owned(&self.databases),
            Source::Mailboxes => owned(&self.mailboxes),
            Source::Partials => owned(&self.partials),
            Source::Gems => owned(&self.gems),
            Source::TestPaths => owned(&self.test_paths),
            Source::Templates => owned(&self.templates),
            Source::Controllers => owned(&self.controllers),
            Source::ControllerClasses => std::iter::once("ApplicationController".to_string())
                .chain(
                    self.controllers
                        .iter()
                        .map(|controller| format!("{}Controller", camelize(controller))),
                )
                .collect(),
            Source::Mailers => owned(&self.mailers),
            Source::Jobs => owned(&self.jobs),
            Source::Channels => owned(&self.channels),
            Source::Migrations => owned(&self.migrations),
            Source::StimulusControllers => owned(&self.stimulus_controllers),
        }
    }

    pub(crate) fn columns(&self) -> &[String] {
        self.tables
            .get(&self.table)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The type of the column `name` of the file's model, as in `string`.
    pub(crate) fn column_type(&self, name: &str) -> Option<&str> {
        self.column_types
            .get(&self.table)?
            .get(name)
            .map(String::as_str)
    }

    pub(crate) fn columns_of_model(&self, class: &str) -> Vec<String> {
        self.tables
            .get(&table_for_class(class))
            .cloned()
            .unwrap_or_default()
    }

    /// The names of the associations the model `class` declares.
    pub(crate) fn associations_of_model(&self, class: &str) -> Vec<String> {
        self.model_associations
            .get(class)
            .into_iter()
            .flatten()
            .map(|association| association.name.clone())
            .collect()
    }

    /// The class of the association `name` the file declares.
    pub(crate) fn file_association_class(&self, name: &str) -> Option<String> {
        self.file_associations
            .iter()
            .find(|association| association.name == name)
            .map(|association| association.class.clone())
    }

    /// Whether the class may already have the method `name` without the
    /// file defining it: from its columns or associations, or from a base
    /// class or concern of the project.
    pub(crate) fn provides_method(&self, name: &str) -> bool {
        if self.inherited_methods.iter().any(|method| method == name) {
            return true;
        }
        self.columns().iter().any(|column| {
            [
                format!("{column}?"),
                format!("{column}_changed?"),
                format!("saved_change_to_{column}?"),
                format!("will_save_change_to_{column}?"),
                format!("{column}_previously_changed?"),
            ]
            .contains(&name.to_string())
        }) || self
            .file_associations
            .iter()
            .any(|association| name == association.name || name == format!("{}?", association.name))
    }
}

/// The folder above `path` that holds a Rails app.
pub(crate) async fn rails_root(fs: &Arc<dyn Fs>, path: &Path) -> Option<PathBuf> {
    for directory in path.ancestors().skip(1) {
        if fs.is_file(&directory.join("config/application.rb")).await {
            return Some(directory.to_path_buf());
        }
    }
    None
}

/// The files under `directory`, each with its path relative to it.
pub(crate) async fn files(fs: &Arc<dyn Fs>, directory: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Some(mut entries) = fs.read_dir(&next).await.log_err() else {
            continue;
        };
        while let Some(entry) = entries.next().await {
            let Some(entry) = entry.log_err() else {
                continue;
            };
            // A symlinked folder can point back up the tree, which would make
            // the walk endless, so only real folders are entered.
            let Some(metadata) = fs.metadata(&entry).await.log_err().flatten() else {
                continue;
            };
            if metadata.is_dir {
                if !metadata.is_symlink {
                    pending.push(entry);
                }
            } else if let Ok(relative) = entry.strip_prefix(directory) {
                let relative = relative.to_string_lossy().replace('\\', "/");
                found.push((entry.clone(), relative));
            }
        }
    }
    found
}

fn file_class(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("class ")?;
        let name = rest.split(|character: char| character.is_whitespace() || character == '<');
        name.into_iter()
            .next()
            .filter(|name| name.chars().next().is_some_and(char::is_uppercase))
            .map(str::to_string)
    })
}

fn explicit_table_name(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("self.table_name")?;
        let value = value.trim_start().strip_prefix('=')?.trim();
        Some(
            value
                .trim_matches(|character| character == '"' || character == '\'')
                .to_string(),
        )
    })
}

/// The table of the model `class`, or of the resource of a controller.
fn table_for_class(class: &str) -> String {
    let name = class.rsplit("::").next().unwrap_or(class);
    match name.strip_suffix("Controller") {
        Some(resource) => underscore(resource),
        None => pluralize(&underscore(name)),
    }
}

fn public_methods(text: &str) -> Vec<String> {
    let mut methods = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if matches!(trimmed, "private" | "protected") {
            break;
        }
        if let Some(name) = method_name(trimmed)
            && !name.starts_with("self.")
        {
            methods.push(name);
        }
    }
    methods.dedup();
    methods
}

/// Every method the file defines, public or not.
pub(crate) fn defined_methods(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| method_name(line.trim()))
        .collect()
}

fn method_name(line: &str) -> Option<String> {
    let rest = line.strip_prefix("def ")?;
    let name = rest
        .split(|character: char| character.is_whitespace() || character == '(' || character == ';')
        .next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// The attributes the file declares that may have no column.
fn virtual_attributes(text: &str) -> Vec<String> {
    let mut attributes = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let (call, arguments) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let symbols = symbol_arguments(arguments);
        match call {
            "attr_accessor" | "attr_writer" => attributes.extend(symbols),
            "attribute" => attributes.extend(symbols.into_iter().take(1)),
            // The first argument is the column that stores them.
            "store_accessor" => attributes.extend(symbols.into_iter().skip(1)),
            "has_secure_password" => {
                let name = symbols
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "password".to_string());
                let confirmation = format!("{name}_confirmation");
                attributes.push(name);
                attributes.push(confirmation);
            }
            _ => {}
        }
    }
    let mut unique = Vec::new();
    for attribute in attributes {
        if !unique.contains(&attribute) {
            unique.push(attribute);
        }
    }
    unique
}

/// The attributes the file declares with `attribute`.
fn typed_attributes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("attribute "))
        .filter_map(|arguments| symbol_arguments(arguments).into_iter().next())
        .collect()
}

/// The leading symbol arguments of a call, such as `name` and `email` in
/// `:name, :email, default: nil`.
fn symbol_arguments(arguments: &str) -> Vec<String> {
    arguments
        .split(',')
        .map(str::trim)
        .map_while(|argument| argument.strip_prefix(':'))
        .map(|name| {
            name.chars()
                .take_while(|character| character.is_alphanumeric() || *character == '_')
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .collect()
}

fn associations(text: &str) -> Vec<Association> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let kind = [
                "has_many",
                "has_one",
                "belongs_to",
                "has_and_belongs_to_many",
            ]
            .into_iter()
            .find(|kind| line.starts_with(&format!("{kind} :")))?;
            let rest = line.get(kind.len() + 2..)?;
            let name = rest
                .split(|character: char| !(character.is_alphanumeric() || character == '_'))
                .next()?
                .to_string();
            let class = rest
                .split("class_name:")
                .nth(1)
                .and_then(|value| {
                    value
                        .trim()
                        .trim_start_matches(['"', '\''])
                        .split(['"', '\''])
                        .next()
                        .map(str::to_string)
                })
                .unwrap_or_else(|| {
                    class_for_association(
                        &name,
                        matches!(kind, "has_many" | "has_and_belongs_to_many"),
                    )
                });
            Some(Association { name, class })
        })
        .collect()
}

/// The tables `db/schema.rb` creates, with their columns.
fn schema_tables(schema: &str) -> HashMap<String, Vec<String>> {
    schema_columns(schema)
        .into_iter()
        .map(|(table, columns)| {
            let names = columns.into_iter().map(|(name, _)| name).collect();
            (table, names)
        })
        .collect()
}

/// The types of the columns of each table, as in `string` for `t.string "email"`.
fn schema_column_types(schema: &str) -> HashMap<String, HashMap<String, String>> {
    schema_columns(schema)
        .into_iter()
        .map(|(table, columns)| (table, columns.into_iter().collect()))
        .collect()
}

fn schema_columns(schema: &str) -> HashMap<String, Vec<(String, String)>> {
    let mut tables = HashMap::new();
    let mut current: Option<(String, Vec<(String, String)>)> = None;
    for line in schema.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("create_table ") {
            let name = quoted(rest).unwrap_or_default();
            current = Some((name, Vec::new()));
        } else if line == "end" {
            if let Some((name, columns)) = current.take() {
                tables.insert(name, columns);
            }
        } else if let Some((_, columns)) = current.as_mut()
            && let Some(definition) = line.strip_prefix("t.")
            && !definition.starts_with("index")
            && let Some(column) = quoted(line)
        {
            let column_type = definition
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            columns.push((column, column_type));
        }
    }
    tables
}

fn quoted(text: &str) -> Option<String> {
    let start = text.find('"')? + 1;
    let length = text.get(start..)?.find('"')?;
    text.get(start..start + length).map(str::to_string)
}

fn yaml_top_keys(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            line.chars()
                .next()
                .is_some_and(|character| character.is_ascii_alphabetic())
        })
        .filter_map(|line| line.split(':').next())
        .map(|key| key.trim().to_string())
        .collect()
}

/// The databases of `development` in `config/database.yml` when it has more
/// than one: the keys whose values are their own settings.
fn database_names(text: &str) -> Vec<String> {
    let lines = text.lines().collect::<Vec<_>>();
    let Some(start) = lines
        .iter()
        .position(|line| line.starts_with("development:"))
    else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (index, line) in lines.iter().enumerate().skip(start + 1) {
        if line
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
        {
            break;
        }
        let trimmed = line.trim_end();
        let is_key = trimmed.len() - trimmed.trim_start().len() == 2
            && trimmed.ends_with(':')
            && !trimmed.trim_start().starts_with('<');
        let opens_settings = lines
            .get(index + 1)
            .is_some_and(|next| next.len() - next.trim_start().len() > 2);
        if is_key && opens_settings {
            names.push(trimmed.trim().trim_end_matches(':').to_string());
        }
    }
    names
}

/// `messages/message` for `messages/_message.html.erb`.
fn partial_name(relative: &str) -> Option<String> {
    let (directory, file) = relative.rsplit_once('/')?;
    let name = file.strip_prefix('_')?.split('.').next()?;
    (!name.is_empty()).then(|| format!("{directory}/{name}"))
}

/// `posts/show` for `posts/show.html.erb`; `None` for a partial, a layout or
/// a file outside a folder, which no controller renders as a page.
fn template_name(relative: &str) -> Option<String> {
    let (directory, file) = relative.rsplit_once('/')?;
    if file.starts_with('_') || directory == "layouts" || directory.starts_with("layouts/") {
        return None;
    }
    let name = file.split('.').next()?;
    (!name.is_empty()).then(|| format!("{directory}/{name}"))
}

/// `admin/posts` for `admin/posts_controller.rb` with the suffix
/// `_controller.rb`; `None` for another file, a concern, or the application's
/// base class, which no generator made.
fn generated_name(relative: &str, suffix: &str) -> Option<String> {
    let name = relative.strip_suffix(suffix)?;
    let is_base = name == "application" || name.starts_with("application_");
    let is_shared = name.starts_with("concerns/") || name.starts_with("application_cable/");
    (!name.is_empty() && !is_base && !is_shared).then(|| name.to_string())
}

/// `add_email_to_users` for `20240101120000_add_email_to_users.rb`.
fn migration_name(relative: &str) -> Option<String> {
    let (version, name) = relative.strip_suffix(".rb")?.split_once('_')?;
    (!version.is_empty() && version.chars().all(|character| character.is_ascii_digit()))
        .then(|| name.to_string())
}

/// The folders and test files among `files`, which are relative to `test/`,
/// as paths relative to the project. Fixtures and helpers hold no tests.
fn test_paths(files: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    for file in files {
        if !file.ends_with("_test.rb") || file.starts_with("fixtures/") {
            continue;
        }
        let mut folder = String::from("test");
        let mut segments = file.split('/').peekable();
        while let Some(segment) = segments.next() {
            folder.push('/');
            folder.push_str(segment);
            if segments.peek().is_some() {
                paths.push(folder.clone());
            }
        }
        paths.push(folder);
    }
    paths.sort();
    paths.dedup();
    paths
}

/// The class Rails infers for an association named `name`.
pub(crate) fn class_for_association(name: &str, plural: bool) -> String {
    if plural {
        camelize(&singularize(name))
    } else {
        camelize(name)
    }
}

pub(crate) fn camelize(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            segment
                .split('_')
                .map(|word| {
                    let mut characters = word.chars();
                    characters
                        .next()
                        .map(|first| first.to_uppercase().chain(characters).collect::<String>())
                        .unwrap_or_default()
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("::")
}

pub(crate) fn underscore(name: &str) -> String {
    let characters = name.chars().collect::<Vec<_>>();
    let mut result = String::new();
    for (index, character) in characters.iter().enumerate() {
        if character.is_uppercase() && index > 0 {
            let previous = characters[index - 1];
            let next_is_lower = characters
                .get(index + 1)
                .is_some_and(|next| next.is_lowercase());
            if previous.is_lowercase()
                || previous.is_ascii_digit()
                || (previous.is_uppercase() && next_is_lower)
            {
                result.push('_');
            }
        }
        result.extend(character.to_lowercase());
    }
    result
}

pub(crate) fn pluralize(word: &str) -> String {
    if word.is_empty() {
        return String::new();
    }
    for (singular, plural) in [("person", "people"), ("child", "children"), ("man", "men")] {
        if let Some(stem) = word.strip_suffix(singular) {
            return format!("{stem}{plural}");
        }
    }
    if ["x", "ch", "ss", "sh", "status", "alias"]
        .iter()
        .any(|ending| word.ends_with(ending))
    {
        return format!("{word}es");
    }
    if let Some(stem) = word.strip_suffix('y')
        && !stem.ends_with(['a', 'e', 'i', 'o', 'u'])
    {
        return format!("{stem}ies");
    }
    if word.ends_with('s') {
        return word.to_string();
    }
    format!("{word}s")
}

pub(crate) fn singularize(word: &str) -> String {
    for (singular, plural) in [("person", "people"), ("child", "children"), ("man", "men")] {
        if let Some(stem) = word.strip_suffix(plural) {
            return format!("{stem}{singular}");
        }
    }
    for ending in ["xes", "ches", "sses", "shes", "statuses", "aliases"] {
        if word.ends_with(ending) {
            return word[..word.len() - 2].to_string();
        }
    }
    if let Some(stem) = word.strip_suffix("ies")
        && !stem.ends_with(['a', 'e', 'i', 'o', 'u'])
    {
        return format!("{stem}y");
    }
    match word.strip_suffix('s') {
        Some(stem) if !stem.ends_with('s') => stem.to_string(),
        _ => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inflections() {
        assert_eq!(table_for_class("LineItem"), "line_items");
        assert_eq!(table_for_class("Admin::Category"), "categories");
        assert_eq!(table_for_class("Person"), "people");
        assert_eq!(table_for_class("Address"), "addresses");
        assert_eq!(table_for_class("Admin::PostsController"), "posts");
        assert_eq!(table_for_class("HTMLPage"), "html_pages");
        assert_eq!(singularize("categories"), "category");
        assert_eq!(singularize("addresses"), "address");
        assert_eq!(singularize("statuses"), "status");
        assert_eq!(singularize("comments"), "comment");
        assert_eq!(camelize("admin/line_item"), "Admin::LineItem");
    }

    #[test]
    fn test_schema_tables() {
        let schema = r#"
ActiveRecord::Schema[8.0].define(version: 2025_01_01_000000) do
  create_table "users", force: :cascade do |t|
    t.string "email", null: false
    t.bigint "account_id"
    t.datetime "created_at", null: false
    t.index ["email"], name: "index_users_on_email", unique: true
  end
end
"#;
        let tables = schema_tables(schema);
        assert_eq!(
            tables.get("users"),
            Some(&vec![
                "email".to_string(),
                "account_id".to_string(),
                "created_at".to_string()
            ])
        );
        let types = schema_column_types(schema);
        let users = types.get("users");
        assert_eq!(
            users
                .and_then(|columns| columns.get("email"))
                .map(String::as_str),
            Some("string")
        );
        assert_eq!(
            users
                .and_then(|columns| columns.get("account_id"))
                .map(String::as_str),
            Some("bigint")
        );
    }

    #[test]
    fn test_methods_source() {
        let mut facts = ProjectFacts::of_file(
            "class Post < ApplicationRecord\n  def publish\n  end\n\n  def self.recent\n  end\n\n  private\n\n  def set_slug\n  end\nend\n",
        );
        facts.inherited_methods = vec!["publish".to_string(), "current_user".to_string()];
        assert_eq!(
            facts.items(Source::Methods),
            vec![
                "publish".to_string(),
                "set_slug".to_string(),
                "current_user".to_string()
            ]
        );
    }

    #[test]
    fn test_virtual_attributes() {
        let text = "class User < ApplicationRecord\n  has_secure_password\n  attr_accessor :terms, :invite_code\n  attribute :age, :integer, default: 0\n  store_accessor :settings, :theme, :locale\n  attr_reader :token\nend\n";
        assert_eq!(
            virtual_attributes(text),
            vec![
                "password",
                "password_confirmation",
                "terms",
                "invite_code",
                "age",
                "theme",
                "locale"
            ]
        );
        assert_eq!(typed_attributes(text), vec!["age"]);
        assert_eq!(
            virtual_attributes("  has_secure_password :recovery_password, validations: false\n"),
            vec!["recovery_password", "recovery_password_confirmation"]
        );
    }

    #[test]
    fn test_file_facts() {
        let text = "class Post < ApplicationRecord\n  belongs_to :author, class_name: \"User\"\n  has_many :comments\n\n  def self.build\n  end\n\n  def publish\n  end\n\n  private\n\n  def secret\n  end\nend\n";
        let facts = ProjectFacts::of_file(text);
        assert_eq!(facts.table, "posts");
        assert_eq!(facts.public_methods, vec!["publish".to_string()]);
        assert_eq!(
            facts.file_association_class("author").as_deref(),
            Some("User")
        );
        assert_eq!(
            facts.file_association_class("comments").as_deref(),
            Some("Comment")
        );
        assert!(facts.provides_method("author"));
        assert!(!facts.provides_method("secret"));
    }

    #[test]
    fn test_command_paths() {
        assert_eq!(
            template_name("posts/show.html.erb").as_deref(),
            Some("posts/show")
        );
        assert_eq!(template_name("posts/_form.html.erb"), None);
        assert_eq!(template_name("layouts/application.html.erb"), None);
        assert_eq!(template_name("index.html.erb"), None);
        assert_eq!(
            generated_name("admin/posts_controller.rb", "_controller.rb").as_deref(),
            Some("admin/posts")
        );
        assert_eq!(
            generated_name("application_controller.rb", "_controller.rb"),
            None
        );
        assert_eq!(
            generated_name("concerns/authentication.rb", "_controller.rb"),
            None
        );
        assert_eq!(
            generated_name("application_cable/channel.rb", "_channel.rb"),
            None
        );
        assert_eq!(
            migration_name("20240101120000_add_email_to_users.rb").as_deref(),
            Some("add_email_to_users")
        );
        assert_eq!(migration_name("schema.rb"), None);
        let files = [
            "models/user_test.rb",
            "test_helper.rb",
            "fixtures/users.yml",
            "system/admin/posts_test.rb",
        ]
        .map(str::to_string);
        assert_eq!(
            test_paths(&files),
            vec![
                "test/models",
                "test/models/user_test.rb",
                "test/system",
                "test/system/admin",
                "test/system/admin/posts_test.rb",
            ]
        );
    }

    #[test]
    fn test_config_names() {
        let database = "default: &default\n  adapter: sqlite3\n\ndevelopment:\n  primary:\n    <<: *default\n  primary_replica:\n    <<: *default\n    replica: true\n  queue:\n    <<: *default\ntest:\n  <<: *default\n";
        assert_eq!(
            database_names(database),
            vec!["primary", "primary_replica", "queue"]
        );
        assert_eq!(
            database_names("development:\n  <<: *default\n  database: app\n"),
            Vec::<String>::new()
        );
        assert_eq!(
            yaml_top_keys("test:\n  service: Disk\n\nlocal:\n  service: Disk\n# amazon:\n"),
            vec!["test", "local"]
        );
        assert_eq!(
            partial_name("messages/_message.html.erb").as_deref(),
            Some("messages/message")
        );
        assert_eq!(partial_name("messages/show.html.erb"), None);
    }
}
