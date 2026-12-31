((comment) @injection.content
  (#set! injection.language "comment"))

; SQL -----------------------------------------------------------------------------
([
  ; function calls
  (call
    [
      (attribute
        attribute: (identifier))
      (identifier)
    ]
    arguments: (argument_list
      (comment) @_comment
      (string
        (string_content) @injection.content) @injection.host))
  ; string variables
  ((comment) @_comment
    .
    (expression_statement
      (assignment
        right: (string
          (string_content) @injection.content) @injection.host)))
  ; first string variable in a block
  ((comment) @_comment
    .
    (block
      .
      (expression_statement
        (assignment
          right: (string
            (string_content) @injection.content) @injection.host))))
]
  (#match? @_comment "^(#|#\\s+)(?i:sql)\\s*$")
  (#set! injection.language "sql"))

; Ported from https://github.com/helix-editor/helix/blob/master/runtime/queries/python/injections.scm
; with concatenated strings added.
; Match all 10 functions in the `re` module from the standard library
; that takes a regex pattern as first argument.
; https://docs.python.org/3/library/re.html#functions
; The pattern must be a raw, non-interpolated string
; it must either be the first positional argument or a keyword argument with keyword `pattern`
(call
  function: (attribute
    object: (identifier) @_module (#eq? @_module "re")
    attribute: (identifier) @_function (#any-of? @_function "compile" "search" "match" "prefixmatch" "fullmatch" "sub" "subn" "findall" "finditer" "split"))
  arguments: (argument_list
    "(" . (comment)* @_leading . [
        (string
            .
            (string_start) @_start
            .
            (string_content) @injection.content
            .
            (string_end)
            .)
    ])
  (#match? @_start "(?i)^(br|rb?)[\"']")
  (#not-match? @_leading "^(#|#\\s+)(?i:sql)\\s*$")
  (#set! injection.language "regex")) @injection.host

(call
    function: (attribute
        object: (identifier) @_module
        attribute: (identifier) @_function (#any-of? @_function "compile" "search" "match" "prefixmatch" "fullmatch" "sub" "subn" "findall" "finditer" "split"))
    arguments: (argument_list
        (keyword_argument
            name: (identifier) @_keyword
            value: (string
                .
                (string_start) @_start
                .
                (string_content) @injection.content
                .
                (string_end)
                .)))
    (#eq? @_module "re")
    (#eq? @_keyword "pattern")
    (#match? @_start "(?i)^(br|rb?)[\"']")
    (#set! injection.language "regex")) @injection.host
