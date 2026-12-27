//! What the view designer's inspector offers to set: the attributes of HTML
//! elements, the options of Rails helpers and the properties of CSS, each
//! with the kind of value it takes.

/// The kind of value a property takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Text: an attribute's value, or a helper option's string.
    Text,
    /// Ruby, written as it's typed, such as a path helper or a symbol.
    Ruby,
    /// On or off: an HTML attribute that's there or not, or a helper option
    /// set to `true`.
    Flag,
    /// Text that's usually one of these values.
    Choice(&'static [&'static str]),
    /// Ruby that's usually one of these values, such as `:delete`.
    RubyChoice(&'static [&'static str]),
}

impl Kind {
    /// Whether the value is written as a Ruby string in a helper's options.
    pub(crate) fn is_text(self) -> bool {
        matches!(self, Kind::Text | Kind::Choice(_))
    }

    pub(crate) fn choices(self) -> &'static [&'static str] {
        match self {
            Kind::Choice(choices) | Kind::RubyChoice(choices) => choices,
            _ => &[],
        }
    }
}

/// A property the inspector lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Def {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
}

// These are macros rather than functions so the lists written with them in
// `match` arms are `'static`: a struct literal is promoted to a constant,
// a function call isn't.
macro_rules! text {
    ($name:literal) => {
        Def {
            name: $name,
            kind: Kind::Text,
        }
    };
}

macro_rules! ruby {
    ($name:literal) => {
        Def {
            name: $name,
            kind: Kind::Ruby,
        }
    };
}

macro_rules! flag {
    ($name:literal) => {
        Def {
            name: $name,
            kind: Kind::Flag,
        }
    };
}

macro_rules! choice {
    ($name:literal, $choices:expr $(,)?) => {
        Def {
            name: $name,
            kind: Kind::Choice($choices),
        }
    };
}

macro_rules! ruby_choice {
    ($name:literal, $choices:expr $(,)?) => {
        Def {
            name: $name,
            kind: Kind::RubyChoice($choices),
        }
    };
}

// Shared values

const BOOLEAN: &[&str] = &["true", "false"];
const TARGETS: &[&str] = &["_blank", "_self", "_parent", "_top"];
const LOADING: &[&str] = &["lazy", "eager"];
const DECODING: &[&str] = &["async", "sync", "auto"];
const PRIORITY: &[&str] = &["high", "low", "auto"];
const CROSS_ORIGIN: &[&str] = &["anonymous", "use-credentials"];
const REFERRER_POLICY: &[&str] = &[
    "no-referrer",
    "no-referrer-when-downgrade",
    "origin",
    "origin-when-cross-origin",
    "same-origin",
    "strict-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];
const LINK_RELATIONS: &[&str] = &[
    "noopener",
    "noreferrer",
    "nofollow",
    "external",
    "alternate",
    "author",
    "bookmark",
    "help",
    "license",
    "next",
    "prev",
    "tag",
];
const AUTOCOMPLETE: &[&str] = &[
    "on",
    "off",
    "name",
    "given-name",
    "family-name",
    "email",
    "username",
    "current-password",
    "new-password",
    "one-time-code",
    "tel",
    "url",
    "organization",
    "street-address",
    "address-line1",
    "address-level2",
    "postal-code",
    "country",
    "bday",
    "cc-number",
];
const INPUT_MODES: &[&str] = &[
    "none", "text", "decimal", "numeric", "tel", "search", "email", "url",
];
const INPUT_TYPES: &[&str] = &[
    "text",
    "email",
    "password",
    "number",
    "tel",
    "url",
    "search",
    "date",
    "time",
    "datetime-local",
    "month",
    "week",
    "color",
    "range",
    "checkbox",
    "radio",
    "file",
    "hidden",
    "submit",
    "reset",
    "button",
    "image",
];
const BUTTON_TYPES: &[&str] = &["button", "submit", "reset"];
const FORM_METHODS: &[&str] = &["get", "post", "dialog"];
const ENCODINGS: &[&str] = &[
    "application/x-www-form-urlencoded",
    "multipart/form-data",
    "text/plain",
];
const PRELOAD: &[&str] = &["none", "metadata", "auto"];
const RUBY_METHODS: &[&str] = &[":get", ":post", ":patch", ":put", ":delete"];

// HTML

/// The attributes every element takes, besides `id` and `class`.
pub(crate) const GLOBAL_ATTRIBUTES: &[Def] = &[
    text!("title"),
    text!("lang"),
    choice!("dir", &["ltr", "rtl", "auto"]),
    flag!("hidden"),
    text!("tabindex"),
    text!("accesskey"),
    choice!("contenteditable", &["true", "false", "plaintext-only"]),
    choice!("draggable", BOOLEAN),
    choice!("spellcheck", BOOLEAN),
    choice!("translate", &["yes", "no"]),
    flag!("inert"),
    choice!("popover", &["auto", "manual", "hint"]),
    flag!("autofocus"),
    choice!(
        "autocapitalize",
        &["off", "none", "on", "sentences", "words", "characters"],
    ),
    choice!(
        "enterkeyhint",
        &["enter", "done", "go", "next", "previous", "search", "send"],
    ),
    choice!("inputmode", INPUT_MODES),
    text!("slot"),
    text!("nonce"),
];

/// The ARIA role and attributes, which tell assistive technology what an
/// element is.
pub(crate) const ACCESSIBILITY_ATTRIBUTES: &[Def] = &[
    choice!(
        "role",
        &[
            "alert",
            "banner",
            "button",
            "checkbox",
            "complementary",
            "contentinfo",
            "dialog",
            "form",
            "heading",
            "img",
            "link",
            "list",
            "listitem",
            "main",
            "menu",
            "menuitem",
            "navigation",
            "none",
            "presentation",
            "progressbar",
            "region",
            "search",
            "status",
            "switch",
            "tab",
            "tablist",
            "tabpanel",
            "tooltip",
        ],
    ),
    text!("aria-label"),
    text!("aria-labelledby"),
    text!("aria-describedby"),
    text!("aria-description"),
    text!("aria-controls"),
    text!("aria-owns"),
    text!("aria-errormessage"),
    choice!("aria-hidden", BOOLEAN),
    choice!("aria-expanded", BOOLEAN),
    choice!(
        "aria-current",
        &["page", "step", "location", "date", "time", "true", "false"],
    ),
    choice!("aria-live", &["off", "polite", "assertive"]),
    choice!("aria-atomic", BOOLEAN),
    choice!("aria-busy", BOOLEAN),
    choice!("aria-disabled", BOOLEAN),
    choice!("aria-readonly", BOOLEAN),
    choice!("aria-required", BOOLEAN),
    choice!("aria-invalid", &["true", "false", "grammar", "spelling"]),
    choice!("aria-pressed", &["true", "false", "mixed"]),
    choice!("aria-checked", &["true", "false", "mixed"]),
    choice!("aria-selected", BOOLEAN),
    choice!(
        "aria-haspopup",
        &["true", "false", "menu", "listbox", "tree", "grid", "dialog"],
    ),
    choice!("aria-modal", BOOLEAN),
    choice!("aria-orientation", &["horizontal", "vertical"]),
    choice!("aria-sort", &["ascending", "descending", "none", "other"]),
    text!("aria-level"),
    text!("aria-valuenow"),
    text!("aria-valuemin"),
    text!("aria-valuemax"),
    text!("aria-valuetext"),
    text!("aria-placeholder"),
    text!("aria-keyshortcuts"),
    text!("aria-roledescription"),
];

/// The `data-*` attributes Turbo and Stimulus read.
pub(crate) const HOTWIRE_ATTRIBUTES: &[Def] = &[
    text!("data-controller"),
    text!("data-action"),
    choice!("data-turbo", BOOLEAN),
    choice!("data-turbo-frame", &["_top", "_self"]),
    choice!("data-turbo-action", &["advance", "replace"]),
    choice!(
        "data-turbo-method",
        &["get", "post", "patch", "put", "delete"]
    ),
    text!("data-turbo-confirm"),
    text!("data-turbo-submits-with"),
    flag!("data-turbo-stream"),
    choice!("data-turbo-prefetch", BOOLEAN),
    flag!("data-turbo-preload"),
    flag!("data-turbo-permanent"),
    flag!("data-turbo-temporary"),
    choice!("data-turbo-track", &["reload", "dynamic"]),
];

/// The attributes of an element of `tag` besides the global ones.
pub(crate) fn tag_attributes(tag: &str) -> &'static [Def] {
    match tag {
        "a" => &[
            text!("href"),
            choice!("target", TARGETS),
            choice!("rel", LINK_RELATIONS),
            text!("download"),
            text!("hreflang"),
            text!("type"),
            choice!("referrerpolicy", REFERRER_POLICY),
            text!("ping"),
        ],
        "area" => &[
            text!("href"),
            text!("alt"),
            text!("coords"),
            choice!("shape", &["rect", "circle", "poly", "default"]),
            choice!("target", TARGETS),
            text!("download"),
            choice!("rel", LINK_RELATIONS),
            choice!("referrerpolicy", REFERRER_POLICY),
        ],
        "audio" => &[
            text!("src"),
            flag!("controls"),
            flag!("autoplay"),
            flag!("loop"),
            flag!("muted"),
            choice!("preload", PRELOAD),
            choice!("crossorigin", CROSS_ORIGIN),
        ],
        "video" => &[
            text!("src"),
            text!("poster"),
            text!("width"),
            text!("height"),
            flag!("controls"),
            flag!("autoplay"),
            flag!("loop"),
            flag!("muted"),
            flag!("playsinline"),
            choice!("preload", PRELOAD),
            choice!("crossorigin", CROSS_ORIGIN),
        ],
        "base" => &[text!("href"), choice!("target", TARGETS)],
        "blockquote" | "q" => &[text!("cite")],
        "del" | "ins" => &[text!("cite"), text!("datetime")],
        "button" => &[
            choice!("type", BUTTON_TYPES),
            text!("name"),
            text!("value"),
            flag!("disabled"),
            text!("form"),
            text!("formaction"),
            choice!("formenctype", ENCODINGS),
            choice!("formmethod", FORM_METHODS),
            flag!("formnovalidate"),
            choice!("formtarget", TARGETS),
            text!("popovertarget"),
            choice!("popovertargetaction", &["show", "hide", "toggle"]),
        ],
        "canvas" => &[text!("width"), text!("height")],
        "col" | "colgroup" => &[text!("span")],
        "data" => &[text!("value")],
        "details" => &[flag!("open"), text!("name")],
        "dialog" => &[flag!("open")],
        "embed" => &[text!("src"), text!("type"), text!("width"), text!("height")],
        "fieldset" => &[flag!("disabled"), text!("form"), text!("name")],
        "form" => &[
            text!("action"),
            choice!("method", FORM_METHODS),
            choice!("enctype", ENCODINGS),
            choice!("target", TARGETS),
            choice!("autocomplete", &["on", "off"]),
            flag!("novalidate"),
            text!("name"),
            text!("accept-charset"),
            text!("rel"),
        ],
        "iframe" => &[
            text!("src"),
            text!("srcdoc"),
            text!("name"),
            text!("width"),
            text!("height"),
            text!("allow"),
            flag!("allowfullscreen"),
            choice!("loading", LOADING),
            choice!("referrerpolicy", REFERRER_POLICY),
            text!("sandbox"),
        ],
        "img" => &[
            text!("src"),
            text!("alt"),
            text!("width"),
            text!("height"),
            text!("srcset"),
            text!("sizes"),
            choice!("loading", LOADING),
            choice!("decoding", DECODING),
            choice!("fetchpriority", PRIORITY),
            choice!("crossorigin", CROSS_ORIGIN),
            choice!("referrerpolicy", REFERRER_POLICY),
            text!("usemap"),
            flag!("ismap"),
        ],
        "input" => &[
            choice!("type", INPUT_TYPES),
            text!("name"),
            text!("value"),
            text!("placeholder"),
            flag!("required"),
            flag!("disabled"),
            flag!("readonly"),
            flag!("checked"),
            choice!("autocomplete", AUTOCOMPLETE),
            text!("min"),
            text!("max"),
            text!("step"),
            text!("minlength"),
            text!("maxlength"),
            text!("pattern"),
            text!("size"),
            flag!("multiple"),
            text!("accept"),
            text!("list"),
            text!("form"),
            text!("dirname"),
            choice!("capture", &["user", "environment"]),
            text!("alt"),
            text!("src"),
            text!("width"),
            text!("height"),
            text!("formaction"),
            choice!("formmethod", FORM_METHODS),
            flag!("formnovalidate"),
            choice!("formtarget", TARGETS),
        ],
        "label" => &[text!("for")],
        "li" => &[text!("value")],
        "link" => &[
            choice!(
                "rel",
                &[
                    "stylesheet",
                    "icon",
                    "preload",
                    "prefetch",
                    "preconnect",
                    "dns-prefetch",
                    "modulepreload",
                    "manifest",
                    "alternate",
                    "canonical",
                ],
            ),
            text!("href"),
            choice!(
                "as",
                &["script", "style", "font", "image", "fetch", "document"],
            ),
            text!("type"),
            text!("media"),
            text!("sizes"),
            choice!("crossorigin", CROSS_ORIGIN),
            text!("integrity"),
            choice!("referrerpolicy", REFERRER_POLICY),
            text!("hreflang"),
            choice!("fetchpriority", PRIORITY),
            flag!("disabled"),
        ],
        "map" => &[text!("name")],
        "meta" => &[
            text!("name"),
            text!("content"),
            text!("charset"),
            choice!(
                "http-equiv",
                &[
                    "content-security-policy",
                    "content-type",
                    "default-style",
                    "refresh",
                    "x-ua-compatible",
                ],
            ),
            text!("media"),
        ],
        "meter" => &[
            text!("value"),
            text!("min"),
            text!("max"),
            text!("low"),
            text!("high"),
            text!("optimum"),
        ],
        "object" => &[
            text!("data"),
            text!("type"),
            text!("name"),
            text!("form"),
            text!("width"),
            text!("height"),
        ],
        "ol" => &[
            flag!("reversed"),
            text!("start"),
            choice!("type", &["1", "a", "A", "i", "I"]),
        ],
        "optgroup" => &[text!("label"), flag!("disabled")],
        "option" => &[
            text!("value"),
            text!("label"),
            flag!("selected"),
            flag!("disabled"),
        ],
        "output" => &[text!("for"), text!("form"), text!("name")],
        "progress" => &[text!("value"), text!("max")],
        "script" => &[
            text!("src"),
            choice!("type", &["module", "importmap", "text/javascript"]),
            flag!("async"),
            flag!("defer"),
            choice!("crossorigin", CROSS_ORIGIN),
            text!("integrity"),
            flag!("nomodule"),
            choice!("referrerpolicy", REFERRER_POLICY),
            choice!("fetchpriority", PRIORITY),
        ],
        "select" => &[
            text!("name"),
            flag!("required"),
            flag!("disabled"),
            flag!("multiple"),
            text!("size"),
            choice!("autocomplete", AUTOCOMPLETE),
            text!("form"),
        ],
        "slot" => &[text!("name")],
        "source" => &[
            text!("src"),
            text!("srcset"),
            text!("sizes"),
            text!("type"),
            text!("media"),
            text!("width"),
            text!("height"),
        ],
        "style" => &[text!("media")],
        "td" => &[text!("colspan"), text!("rowspan"), text!("headers")],
        "th" => &[
            text!("colspan"),
            text!("rowspan"),
            text!("headers"),
            choice!("scope", &["row", "col", "rowgroup", "colgroup"]),
            text!("abbr"),
        ],
        "template" => &[choice!("shadowrootmode", &["open", "closed"])],
        "textarea" => &[
            text!("name"),
            text!("placeholder"),
            text!("rows"),
            text!("cols"),
            flag!("required"),
            flag!("disabled"),
            flag!("readonly"),
            choice!("autocomplete", AUTOCOMPLETE),
            text!("minlength"),
            text!("maxlength"),
            choice!("wrap", &["soft", "hard"]),
            text!("form"),
            text!("dirname"),
        ],
        "time" => &[text!("datetime")],
        "track" => &[
            choice!(
                "kind",
                &[
                    "subtitles",
                    "captions",
                    "descriptions",
                    "chapters",
                    "metadata"
                ],
            ),
            text!("src"),
            text!("srclang"),
            text!("label"),
            flag!("default"),
        ],
        _ => &[],
    }
}

// Rails helpers

const FIELD_OPTIONS: &[Def] = &[
    text!("value"),
    text!("placeholder"),
    flag!("required"),
    flag!("autofocus"),
    flag!("readonly"),
    flag!("disabled"),
    choice!("autocomplete", AUTOCOMPLETE),
    text!("size"),
    text!("minlength"),
    text!("maxlength"),
    text!("pattern"),
    text!("list"),
    choice!("inputmode", INPUT_MODES),
    choice!("spellcheck", BOOLEAN),
];

const RANGE_FIELD_OPTIONS: &[Def] = &[
    text!("value"),
    text!("placeholder"),
    text!("min"),
    text!("max"),
    text!("step"),
    ruby!("in"),
    flag!("required"),
    flag!("autofocus"),
    flag!("readonly"),
    flag!("disabled"),
    choice!("autocomplete", AUTOCOMPLETE),
    text!("list"),
];

const TEXT_AREA_OPTIONS: &[Def] = &[
    text!("placeholder"),
    text!("rows"),
    text!("cols"),
    text!("size"),
    text!("minlength"),
    text!("maxlength"),
    flag!("required"),
    flag!("autofocus"),
    flag!("readonly"),
    flag!("disabled"),
    choice!("wrap", &["soft", "hard"]),
    choice!("spellcheck", BOOLEAN),
    flag!("escape"),
];

const FILE_FIELD_OPTIONS: &[Def] = &[
    text!("accept"),
    flag!("multiple"),
    flag!("direct_upload"),
    flag!("include_hidden"),
    flag!("required"),
    flag!("disabled"),
    choice!("capture", &["user", "environment"]),
];

const SUBMIT_OPTIONS: &[Def] = &[
    text!("name"),
    flag!("disabled"),
    text!("form"),
    text!("formaction"),
    choice!("formmethod", FORM_METHODS),
    flag!("formnovalidate"),
    choice!("formtarget", TARGETS),
];

const BUTTON_OPTIONS: &[Def] = &[
    choice!("type", BUTTON_TYPES),
    text!("name"),
    text!("value"),
    flag!("disabled"),
    text!("form"),
    text!("formaction"),
    choice!("formmethod", FORM_METHODS),
    flag!("formnovalidate"),
    choice!("formtarget", TARGETS),
];

const SELECT_OPTIONS: &[Def] = &[
    flag!("include_blank"),
    text!("prompt"),
    ruby!("selected"),
    ruby!("disabled"),
];

/// The options of the helper `name`, besides the HTML attributes of the tag
/// it makes.
pub(crate) fn helper_options(name: &str) -> &'static [Def] {
    match name {
        "link_to" => &[
            choice!("target", TARGETS),
            choice!("rel", LINK_RELATIONS),
            text!("download"),
            text!("hreflang"),
            text!("type"),
            choice!("referrerpolicy", REFERRER_POLICY),
        ],
        "mail_to" => &[
            text!("subject"),
            text!("body"),
            text!("cc"),
            text!("bcc"),
            text!("reply_to"),
        ],
        "button_to" => &[
            ruby_choice!("method", RUBY_METHODS),
            ruby!("params"),
            text!("form_class"),
            ruby!("form"),
            flag!("disabled"),
            choice!("type", BUTTON_TYPES),
            text!("name"),
            text!("value"),
        ],
        "image_tag" => &[
            text!("alt"),
            text!("size"),
            text!("width"),
            text!("height"),
            text!("srcset"),
            text!("sizes"),
            choice!("loading", LOADING),
            choice!("decoding", DECODING),
            choice!("fetchpriority", PRIORITY),
            choice!("crossorigin", CROSS_ORIGIN),
            choice!("referrerpolicy", REFERRER_POLICY),
            text!("usemap"),
        ],
        "form_with" => &[
            ruby!("model"),
            ruby!("scope"),
            ruby!("url"),
            ruby_choice!("method", RUBY_METHODS),
            ruby!("format"),
            flag!("local"),
            text!("namespace"),
            flag!("multipart"),
            ruby!("builder"),
            ruby!("authenticity_token"),
            flag!("skip_default_ids"),
            ruby!("html"),
            ruby!("data"),
        ],
        "form_for" => &[
            ruby!("url"),
            ruby_choice!("method", RUBY_METHODS),
            ruby!("as"),
            text!("namespace"),
            ruby!("format"),
            ruby!("builder"),
            ruby!("authenticity_token"),
            ruby!("html"),
        ],
        "fields_for" => &[
            ruby!("child_index"),
            flag!("include_id"),
            ruby!("index"),
            ruby!("builder"),
        ],
        "turbo_frame_tag" => &[
            ruby!("src"),
            choice!("loading", LOADING),
            choice!("target", &["_top", "_self"]),
            choice!("refresh", &["morph"]),
            flag!("autoscroll"),
            flag!("disabled"),
            choice!(
                "data-autoscroll-block",
                &["start", "center", "end", "nearest"],
            ),
        ],
        "content_tag" => &[flag!("escape")],
        "render" => &[
            text!("partial"),
            ruby!("locals"),
            ruby!("collection"),
            ruby!("as"),
            ruby!("object"),
            text!("layout"),
            text!("spacer_template"),
            ruby!("cached"),
            ruby!("formats"),
        ],
        "label" | "label_tag" => &[text!("for"), text!("value")],
        "text_field" | "email_field" | "password_field" | "telephone_field" | "phone_field"
        | "url_field" | "search_field" | "color_field" | "text_field_tag" | "email_field_tag"
        | "password_field_tag" | "search_field_tag" => FIELD_OPTIONS,
        "number_field"
        | "number_field_tag"
        | "date_field"
        | "date_field_tag"
        | "datetime_field"
        | "datetime_local_field"
        | "time_field" => RANGE_FIELD_OPTIONS,
        "file_field" => FILE_FIELD_OPTIONS,
        "text_area" | "textarea" | "text_area_tag" | "textarea_tag" => TEXT_AREA_OPTIONS,
        "rich_text_area" | "rich_textarea" => &[
            text!("placeholder"),
            flag!("required"),
            flag!("autofocus"),
            flag!("disabled"),
        ],
        "check_box" | "checkbox" | "check_box_tag" | "checkbox_tag" => &[
            flag!("checked"),
            flag!("disabled"),
            flag!("required"),
            flag!("include_hidden"),
        ],
        "radio_button" => &[flag!("checked"), flag!("disabled"), flag!("required")],
        "select" | "collection_select" => SELECT_OPTIONS,
        "select_tag" => &[
            flag!("include_blank"),
            text!("prompt"),
            flag!("multiple"),
            flag!("disabled"),
            flag!("required"),
            flag!("autofocus"),
        ],
        "submit" | "submit_tag" => SUBMIT_OPTIONS,
        "button" | "button_tag" => BUTTON_OPTIONS,
        _ => &[],
    }
}

/// Whether the helper `name` takes the HTML attributes of the tag it makes
/// among its options. A builder's `select` takes them in a hash of their
/// own, after its options, and `render` and `fields_for` make no tag.
pub(crate) fn helper_takes_attributes(name: &str) -> bool {
    !matches!(
        name,
        "render" | "fields_for" | "select" | "collection_select"
    )
}

// CSS

const ALIGNMENT: &[&str] = &[
    "stretch",
    "flex-start",
    "flex-end",
    "center",
    "baseline",
    "start",
    "end",
];
const DISTRIBUTION: &[&str] = &[
    "flex-start",
    "flex-end",
    "center",
    "space-between",
    "space-around",
    "space-evenly",
    "start",
    "end",
    "stretch",
];
const OVERFLOW: &[&str] = &["visible", "hidden", "clip", "scroll", "auto"];
const SIZES: &[&str] = &[
    "auto",
    "100%",
    "50%",
    "fit-content",
    "max-content",
    "min-content",
];
const BORDER_STYLES: &[&str] = &[
    "none", "solid", "dashed", "dotted", "double", "groove", "ridge", "inset", "outset",
];

/// The CSS properties, layout first, then box, text, and effects.
pub(crate) const CSS_PROPERTIES: &[Def] = &[
    choice!(
        "display",
        &[
            "block",
            "inline",
            "inline-block",
            "flex",
            "inline-flex",
            "grid",
            "inline-grid",
            "contents",
            "none",
        ]
    ),
    choice!(
        "position",
        &["static", "relative", "absolute", "fixed", "sticky"]
    ),
    text!("top"),
    text!("right"),
    text!("bottom"),
    text!("left"),
    text!("inset"),
    text!("z-index"),
    choice!("float", &["none", "left", "right"]),
    choice!("clear", &["none", "left", "right", "both"]),
    choice!("box-sizing", &["content-box", "border-box"]),
    choice!("overflow", OVERFLOW),
    choice!("overflow-x", OVERFLOW),
    choice!("overflow-y", OVERFLOW),
    choice!("visibility", &["visible", "hidden", "collapse"]),
    choice!(
        "flex-direction",
        &["row", "row-reverse", "column", "column-reverse"]
    ),
    choice!("flex-wrap", &["nowrap", "wrap", "wrap-reverse"]),
    choice!("justify-content", DISTRIBUTION),
    choice!("align-items", ALIGNMENT),
    choice!("align-content", DISTRIBUTION),
    choice!(
        "align-self",
        &[
            "auto",
            "stretch",
            "flex-start",
            "flex-end",
            "center",
            "baseline"
        ]
    ),
    text!("gap"),
    text!("row-gap"),
    text!("column-gap"),
    text!("flex"),
    text!("flex-grow"),
    text!("flex-shrink"),
    text!("flex-basis"),
    text!("order"),
    text!("grid-template-columns"),
    text!("grid-template-rows"),
    text!("grid-template-areas"),
    choice!(
        "grid-auto-flow",
        &["row", "column", "dense", "row dense", "column dense"]
    ),
    text!("grid-column"),
    text!("grid-row"),
    text!("grid-area"),
    choice!("justify-items", &["start", "end", "center", "stretch"]),
    choice!(
        "justify-self",
        &["auto", "start", "end", "center", "stretch"]
    ),
    choice!("place-items", &["start", "end", "center", "stretch"]),
    choice!("width", SIZES),
    choice!("height", SIZES),
    text!("min-width"),
    text!("min-height"),
    text!("max-width"),
    text!("max-height"),
    text!("aspect-ratio"),
    choice!(
        "object-fit",
        &["fill", "contain", "cover", "none", "scale-down"]
    ),
    text!("object-position"),
    text!("margin"),
    text!("margin-top"),
    text!("margin-right"),
    text!("margin-bottom"),
    text!("margin-left"),
    text!("padding"),
    text!("padding-top"),
    text!("padding-right"),
    text!("padding-bottom"),
    text!("padding-left"),
    text!("color"),
    choice!(
        "font-family",
        &["system-ui", "sans-serif", "serif", "monospace"]
    ),
    choice!(
        "font-size",
        &[
            "12px", "14px", "16px", "18px", "20px", "24px", "32px", "48px"
        ]
    ),
    choice!(
        "font-weight",
        &["normal", "bold", "300", "400", "500", "600", "700", "800"]
    ),
    choice!("font-style", &["normal", "italic", "oblique"]),
    text!("line-height"),
    text!("letter-spacing"),
    choice!(
        "text-align",
        &["left", "center", "right", "justify", "start", "end"]
    ),
    choice!(
        "text-decoration",
        &["none", "underline", "overline", "line-through"]
    ),
    choice!(
        "text-transform",
        &["none", "uppercase", "lowercase", "capitalize"]
    ),
    choice!("text-overflow", &["clip", "ellipsis"]),
    text!("text-indent"),
    text!("text-shadow"),
    choice!(
        "white-space",
        &[
            "normal",
            "nowrap",
            "pre",
            "pre-wrap",
            "pre-line",
            "break-spaces"
        ]
    ),
    choice!(
        "word-break",
        &["normal", "break-all", "keep-all", "break-word"]
    ),
    choice!("overflow-wrap", &["normal", "break-word", "anywhere"]),
    choice!(
        "vertical-align",
        &[
            "baseline",
            "top",
            "middle",
            "bottom",
            "text-top",
            "text-bottom",
            "sub",
            "super"
        ]
    ),
    choice!(
        "list-style",
        &["none", "disc", "circle", "square", "decimal"]
    ),
    text!("background"),
    text!("background-color"),
    text!("background-image"),
    choice!("background-size", &["auto", "cover", "contain"]),
    choice!(
        "background-position",
        &["center", "top", "bottom", "left", "right"]
    ),
    choice!(
        "background-repeat",
        &[
            "repeat",
            "no-repeat",
            "repeat-x",
            "repeat-y",
            "space",
            "round"
        ]
    ),
    text!("border"),
    text!("border-width"),
    choice!("border-style", BORDER_STYLES),
    text!("border-color"),
    text!("border-radius"),
    text!("border-top"),
    text!("border-right"),
    text!("border-bottom"),
    text!("border-left"),
    text!("outline"),
    text!("outline-offset"),
    text!("opacity"),
    text!("box-shadow"),
    text!("filter"),
    text!("backdrop-filter"),
    text!("transform"),
    text!("transform-origin"),
    text!("transition"),
    text!("animation"),
    choice!(
        "cursor",
        &[
            "auto",
            "default",
            "pointer",
            "text",
            "move",
            "grab",
            "not-allowed",
            "wait",
            "crosshair",
            "help"
        ]
    ),
    choice!("pointer-events", &["auto", "none"]),
    choice!("user-select", &["auto", "none", "text", "all"]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_property_is_listed_twice() {
        let mut lists = vec![
            GLOBAL_ATTRIBUTES,
            ACCESSIBILITY_ATTRIBUTES,
            HOTWIRE_ATTRIBUTES,
            CSS_PROPERTIES,
        ];
        for tag in ["a", "input", "img", "form", "button", "textarea", "video"] {
            lists.push(tag_attributes(tag));
        }
        for name in ["form_with", "link_to", "text_field", "button_to", "render"] {
            lists.push(helper_options(name));
        }
        for list in lists {
            let mut names = list.iter().map(|def| def.name).collect::<Vec<_>>();
            let count = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), count, "{names:?}");
        }
    }
}
