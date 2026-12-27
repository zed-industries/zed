//! The controller action a control of a view sends the browser to: the one
//! that answers a form's submit button, a link or a `button_to`. The view
//! designer opens it on a double click, as Delphi opens the handler of a
//! button.

use language::Point;

use crate::{
    erb_editor::{HelperCall, Node, NodeKind},
    project_facts::{pluralize, singularize, underscore},
    schema_editor::unquote,
};

/// The controller action a control goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ControllerAction {
    /// The controllers that may answer it, by their path under
    /// `app/controllers` without `_controller.rb`, the likeliest first: a
    /// route's name doesn't tell a namespace from a resource's own name.
    pub(crate) controllers: Vec<String>,
    /// The actions that may answer it, the likeliest first: a form shared by
    /// `new` and `edit` creates or updates.
    pub(crate) actions: Vec<String>,
}

/// The action the last of `ancestors`, outermost first, goes to, in the view
/// at `view_path`.
pub(crate) fn controller_action(ancestors: &[&Node], view_path: &str) -> Option<ControllerAction> {
    let (node, outer) = ancestors.split_last()?;
    if let Some(call) = node.helper() {
        match call.name.as_str() {
            "link_to" | "button_to" | "link_to_if" | "link_to_unless" => {
                return link_action(node, &call);
            }
            "submit" | "button" if call.receiver.is_some() => {
                return form_action(outer, view_path);
            }
            "submit_tag" | "button_tag" => return form_action(outer, view_path),
            "form_with" | "form_for" => return form_call_action(&call, view_path),
            _ => return None,
        }
    }
    let attribute = |name: &str| {
        node.attribute(name)
            .and_then(|attribute| attribute.value.clone())
            .map(|value| value.to_ascii_lowercase())
    };
    match node.tag()?.as_str() {
        "button" if !matches!(attribute("type").as_deref(), Some("button" | "reset")) => {
            form_action(outer, view_path)
        }
        "input" if matches!(attribute("type").as_deref(), Some("submit" | "image")) => {
            form_action(outer, view_path)
        }
        "form" => html_form_action(node),
        "a" => path_action(&attribute("href")?, "get"),
        _ => None,
    }
}

/// Where `link_to` or `button_to` goes.
fn link_action(node: &Node, call: &HelperCall) -> Option<ControllerAction> {
    // With a block the URL comes first, as the block is the text; the `_if`
    // and `_unless` forms take a condition before it all.
    let block = matches!(node.kind, NodeKind::Block { .. });
    let conditional = call.name.ends_with("_if") || call.name.ends_with("_unless");
    let index = usize::from(!block) + usize::from(conditional);
    let url = call.positional().nth(index)?;
    let default_method = if call.name == "button_to" {
        "post"
    } else {
        "get"
    };
    let method = http_method(call).unwrap_or_else(|| default_method.to_string());
    url_action(&url.value, &method)
}

/// Where the form among `outer`, outermost first, that a submit button is in
/// goes.
fn form_action(outer: &[&Node], view_path: &str) -> Option<ControllerAction> {
    outer.iter().rev().find_map(|node| {
        if let NodeKind::Block { .. } = node.kind
            && let Some(call) = node.helper()
            && matches!(call.name.as_str(), "form_with" | "form_for")
        {
            return form_call_action(&call, view_path);
        }
        (node.tag().as_deref() == Some("form")).then(|| html_form_action(node))?
    })
}

fn form_call_action(call: &HelperCall, view_path: &str) -> Option<ControllerAction> {
    let method = http_method(call);
    if let Some(url) = keyword(call, "url") {
        return url_action(url, method.as_deref().unwrap_or("post"));
    }
    let model = match call.name.as_str() {
        "form_for" => call
            .positional()
            .next()
            .map(|argument| argument.value.as_str()),
        _ => keyword(call, "model"),
    }?;
    let (controllers, _) = model_controllers(model)?;
    let actions = match method.as_deref() {
        Some("patch" | "put") => vec!["update"],
        Some("post") => vec!["create"],
        // A form for a record creates it in `new` and updates it in `edit`;
        // a partial both share may do either.
        _ => match view_name(view_path) {
            "edit" => vec!["update"],
            "new" => vec!["create"],
            _ => vec!["create", "update"],
        },
    };
    Some(ControllerAction {
        controllers,
        actions: actions.into_iter().map(str::to_string).collect(),
    })
}

fn html_form_action(form: &Node) -> Option<ControllerAction> {
    let value = |name: &str| {
        form.attribute(name)
            .and_then(|attribute| attribute.value.clone())
    };
    let method = value("method").unwrap_or_else(|| "get".to_string());
    path_action(&value("action")?, &method.to_ascii_lowercase())
}

/// The name of the view's template, `edit` for `app/views/posts/edit.html.erb`.
fn view_name(view_path: &str) -> &str {
    let file_name = view_path.rsplit('/').next().unwrap_or(view_path);
    file_name.split('.').next().unwrap_or(file_name)
}

fn keyword<'a>(call: &'a HelperCall, key: &str) -> Option<&'a str> {
    call.arguments
        .iter()
        .find(|argument| argument.key.as_deref() == Some(key))
        .map(|argument| argument.value.trim())
}

/// The HTTP method a call asks for with `method:`, or Turbo's
/// `data: { turbo_method: … }`, in lowercase.
fn http_method(call: &HelperCall) -> Option<String> {
    let symbol = |value: &str| {
        let value = value.trim().trim_start_matches(':');
        let value = unquote(value).unwrap_or_else(|| value.to_string());
        let method = value.to_ascii_lowercase();
        matches!(method.as_str(), "get" | "post" | "patch" | "put" | "delete").then_some(method)
    };
    for key in ["method", "data-turbo-method", "data-method"] {
        if let Some(method) = keyword(call, key).and_then(symbol) {
            return Some(method);
        }
    }
    let data = keyword(call, "data")?;
    for key in ["turbo_method:", "method:"] {
        if let Some(start) = data.find(key) {
            let rest = &data[start + key.len()..];
            let value = rest
                .trim_start()
                .split([',', '}', ' '])
                .next()
                .unwrap_or_default();
            return symbol(value);
        }
    }
    None
}

/// Where a URL written in Ruby goes: a route helper such as
/// `edit_post_path(post)`, a record, an array of a namespace and a record, or
/// a path in a string.
fn url_action(url: &str, method: &str) -> Option<ControllerAction> {
    let url = url.trim();
    if let Some(path) = unquote(url) {
        return path_action(&path, method);
    }
    let name_end = url
        .find(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == '@')
        })
        .unwrap_or(url.len());
    let name = &url[..name_end];
    if let Some(route) = name
        .strip_suffix("_path")
        .or_else(|| name.strip_suffix("_url"))
    {
        return route_action(route, method);
    }
    let (controllers, plural) = model_controllers(url)?;
    Some(ControllerAction {
        controllers,
        actions: vec![resource_action(method, plural).to_string()],
    })
}

/// Where the route named `route`, `edit_admin_post` for
/// `edit_admin_post_path`, goes.
fn route_action(route: &str, method: &str) -> Option<ControllerAction> {
    let (action, resource) = if let Some(resource) = route.strip_prefix("new_") {
        (Some("new"), resource)
    } else if let Some(resource) = route.strip_prefix("edit_") {
        (Some("edit"), resource)
    } else {
        (None, route)
    };
    if resource.is_empty() || resource == "root" {
        return None;
    }
    let words = resource.split('_').collect::<Vec<_>>();
    let plural = words.last().is_some_and(|word| singularize(word) != *word);
    // `admin_posts` may be the posts of the `admin` namespace or a resource
    // of its own; `post_comments`, comments nested in posts.
    let mut controllers = Vec::new();
    for split in 0..words.len() {
        let name = pluralize(&words[split..].join("_"));
        let namespaced = if split == 0 {
            name.clone()
        } else {
            format!("{}/{name}", words[..split].join("/"))
        };
        for controller in [namespaced, name] {
            if !controllers.contains(&controller) {
                controllers.push(controller);
            }
        }
    }
    Some(ControllerAction {
        controllers,
        actions: vec![
            action
                .unwrap_or_else(|| resource_action(method, plural))
                .to_string(),
        ],
    })
}

/// Where a path such as `/admin/posts/new` goes.
fn path_action(path: &str, method: &str) -> Option<ControllerAction> {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if path.contains("://") || path.contains("<%") || path.contains("#{") {
        return None;
    }
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let is_name = |segment: &str| {
        segment
            .chars()
            .all(|character| character.is_ascii_lowercase() || character == '_')
    };
    let (action, segments) = match segments.split_last() {
        Some((last, rest)) if matches!(*last, "new" | "edit") => (Some(*last), rest),
        _ => (None, segments.as_slice()),
    };
    let last_name = segments.iter().rposition(|segment| is_name(segment))?;
    // An id after the resource's name makes it one record's path.
    let member = last_name + 1 < segments.len();
    let names = segments[..=last_name]
        .iter()
        .copied()
        .filter(|segment| is_name(segment))
        .collect::<Vec<_>>();
    let name = names.last()?.to_string();
    let mut controllers = vec![names.join("/")];
    if !controllers.contains(&name) {
        controllers.push(name);
    }
    let action = action.unwrap_or_else(|| resource_action(method, !member));
    Some(ControllerAction {
        controllers,
        actions: vec![action.to_string()],
    })
}

/// The controllers of the record a form or link is given, such as `@post`,
/// `Post.new` or `[:admin, post]`, and whether it names many records.
fn model_controllers(model: &str) -> Option<(Vec<String>, bool)> {
    let model = model.trim();
    let (namespace, record) = match model
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
    {
        Some(inner) => {
            let parts = inner.split(',').map(str::trim).collect::<Vec<_>>();
            let (record, namespace) = parts.split_last()?;
            let namespace = namespace
                .iter()
                .filter_map(|part| part.strip_prefix(':'))
                .collect::<Vec<_>>()
                .join("/");
            (namespace, *record)
        }
        None => (String::new(), model),
    };
    let record = record.trim_start_matches('@');
    let name_end = record
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(record.len());
    let name = &record[..name_end];
    let first = name.chars().next()?;
    if !first.is_alphabetic() {
        return None;
    }
    let name = underscore(name);
    let plural = singularize(&name) != name;
    let resources = pluralize(&singularize(&name));
    let controller = if namespace.is_empty() {
        resources
    } else {
        format!("{namespace}/{resources}")
    };
    Some((vec![controller], plural))
}

/// The action of a resourceful route that `method` asks for, of the
/// resource's records or of one record.
fn resource_action(method: &str, collection: bool) -> &'static str {
    match (method, collection) {
        ("post", _) => "create",
        ("patch" | "put", _) => "update",
        ("delete", _) => "destroy",
        (_, true) => "index",
        (_, false) => "show",
    }
}

/// Where an action is in a controller's source, or where to write it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActionLocation {
    /// The `def` of the action.
    Defined(Point),
    /// No action of those names is defined: the first is written at `at`, as
    /// `text`, with the cursor going to `cursor` in its body.
    Missing {
        at: Point,
        text: String,
        cursor: Point,
    },
}

/// Where the first of `actions` the controller `source` defines is, or where
/// to write the first of them: before its private methods, or at the end of
/// its class.
pub(crate) fn action_location(source: &str, actions: &[String]) -> Option<ActionLocation> {
    let lines = source.lines().collect::<Vec<_>>();
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    for action in actions {
        let defined = lines.iter().position(|line| {
            line.trim_start()
                .strip_prefix("def ")
                .and_then(|rest| rest.trim_start().strip_prefix(action.as_str()))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['(', ' ', ';', '\t', '=']))
        });
        if let Some(row) = defined {
            let column = lines.get(row).map_or(0, |line| indent_of(line));
            return Some(ActionLocation::Defined(Point::new(
                row as u32,
                column as u32,
            )));
        }
    }
    let action = actions.first()?;
    let private = lines
        .iter()
        .position(|line| matches!(line.trim(), "private" | "protected"));
    if let Some(row) = private {
        let indent = lines.get(row).map_or("", |line| &line[..indent_of(line)]);
        let text = format!("{indent}def {action}\n{indent}  \n{indent}end\n\n");
        return Some(ActionLocation::Missing {
            at: Point::new(row as u32, 0),
            text,
            cursor: Point::new(row as u32 + 1, indent.len() as u32 + 2),
        });
    }
    let class_end = lines.iter().rposition(|line| line.trim() == "end")?;
    let indent = lines.get(class_end).map_or(String::new(), |line| {
        format!("{}  ", &line[..indent_of(line)])
    });
    let after_blank = class_end == 0
        || lines
            .get(class_end - 1)
            .is_some_and(|line| line.trim().is_empty() || line.trim_end().ends_with("Controller"));
    let separator = if after_blank { "" } else { "\n" };
    let text = format!("{separator}{indent}def {action}\n{indent}  \n{indent}end\n");
    let body_row = class_end + usize::from(!after_blank) + 1;
    Some(ActionLocation::Missing {
        at: Point::new(class_end as u32, 0),
        text,
        cursor: Point::new(body_row as u32, indent.len() as u32 + 2),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::erb_editor::{ancestry, parse_view};

    fn action_at(view: &str, needle: &str, view_path: &str) -> Option<ControllerAction> {
        let nodes = parse_view(view).ok()?;
        let start = view.find(needle)?;
        let path = ancestry(&nodes, start);
        controller_action(&path, view_path)
    }

    fn target(controllers: &[&str], actions: &[&str]) -> Option<ControllerAction> {
        Some(ControllerAction {
            controllers: controllers.iter().map(|name| name.to_string()).collect(),
            actions: actions.iter().map(|name| name.to_string()).collect(),
        })
    }

    #[test]
    fn test_submit_goes_to_the_forms_action() {
        let form = "<%= form_with(model: customer) do |form| %>\n  <div>\n    <%= form.submit %>\n  </div>\n<% end %>\n";
        assert_eq!(
            action_at(
                form,
                "<%= form.submit",
                "app/views/customers/_form.html.erb"
            ),
            target(&["customers"], &["create", "update"])
        );
        assert_eq!(
            action_at(form, "<%= form.submit", "app/views/customers/edit.html.erb"),
            target(&["customers"], &["update"])
        );
        assert_eq!(
            action_at(form, "<%= form_with", "app/views/customers/new.html.erb"),
            target(&["customers"], &["create"])
        );

        let namespaced = "<%= form_with model: [:admin, @post] do |f| %><%= f.submit %><% end %>";
        assert_eq!(
            action_at(
                namespaced,
                "<%= f.submit",
                "app/views/admin/posts/new.html.erb"
            ),
            target(&["admin/posts"], &["create"])
        );

        let search =
            "<%= form_with url: search_path, method: :get do |f| %><button>Go</button><% end %>";
        assert_eq!(
            action_at(search, "<button", "app/views/home/index.html.erb"),
            target(&["searches"], &["show"])
        );

        let html = "<form action=\"/sessions\" method=\"post\"><input type=\"submit\"></form>";
        assert_eq!(
            action_at(html, "<input", "app/views/sessions/new.html.erb"),
            target(&["sessions"], &["create"])
        );
        assert_eq!(
            action_at(
                "<form><button type=\"button\">x</button></form>",
                "<button",
                "x"
            ),
            None
        );
    }

    #[test]
    fn test_links_go_to_their_routes() {
        let view = "<%= link_to \"Edit\", edit_customer_path(customer) %>\n<%= link_to \"Back\", customers_path %>\n<%= link_to \"Show\", @customer %>\n<%= button_to \"Destroy\", customer, method: :delete %>\n<%= link_to \"New\", new_admin_post_path %>\n<%= link_to \"Out\", session_path, data: { turbo_method: :delete } %>\n<%= link_to \"Home\", root_path %>\n<%= link_to customers_path do %>All<% end %>\n<a href=\"/customers/1/edit\">Edit</a>\n";
        let path = "app/views/customers/show.html.erb";
        assert_eq!(
            action_at(view, "<%= link_to \"Edit\"", path),
            target(&["customers"], &["edit"])
        );
        assert_eq!(
            action_at(view, "<%= link_to \"Back\"", path),
            target(&["customers"], &["index"])
        );
        assert_eq!(
            action_at(view, "<%= link_to \"Show\"", path),
            target(&["customers"], &["show"])
        );
        assert_eq!(
            action_at(view, "<%= button_to", path),
            target(&["customers"], &["destroy"])
        );
        assert_eq!(
            action_at(view, "<%= link_to \"New\"", path),
            target(&["admin_posts", "admin/posts", "posts"], &["new"])
        );
        assert_eq!(
            action_at(view, "<%= link_to \"Out\"", path),
            target(&["sessions"], &["destroy"])
        );
        assert_eq!(action_at(view, "<%= link_to \"Home\"", path), None);
        assert_eq!(
            action_at(view, "<%= link_to customers_path do", path),
            target(&["customers"], &["index"])
        );
        assert_eq!(
            action_at(view, "<a href", path),
            target(&["customers"], &["edit"])
        );
        assert_eq!(action_at(view, "<%= link_to \"Home\"", path), None);
    }

    #[test]
    fn test_action_location() {
        let controller = "class CustomersController < ApplicationController\n  def index\n  end\n\n  def create\n  end\n\n  private\n    def set_customer\n    end\nend\n";
        assert_eq!(
            action_location(controller, &["create".to_string()]),
            Some(ActionLocation::Defined(Point::new(4, 2)))
        );
        assert_eq!(
            action_location(controller, &["created".to_string(), "index".to_string()]),
            Some(ActionLocation::Defined(Point::new(1, 2)))
        );
        assert_eq!(
            action_location(controller, &["archive".to_string()]),
            Some(ActionLocation::Missing {
                at: Point::new(7, 0),
                text: "  def archive\n    \n  end\n\n".to_string(),
                cursor: Point::new(8, 4),
            })
        );

        let empty = "class HomeController < ApplicationController\nend\n";
        assert_eq!(
            action_location(empty, &["index".to_string()]),
            Some(ActionLocation::Missing {
                at: Point::new(1, 0),
                text: "  def index\n    \n  end\n".to_string(),
                cursor: Point::new(2, 4),
            })
        );

        let without_private =
            "class HomeController < ApplicationController\n  def index\n  end\nend\n";
        assert_eq!(
            action_location(without_private, &["about".to_string()]),
            Some(ActionLocation::Missing {
                at: Point::new(3, 0),
                text: "\n  def about\n    \n  end\n".to_string(),
                cursor: Point::new(5, 4),
            })
        );
    }
}
