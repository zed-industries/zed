(comment) @comment.inclusive

(string) @string

; Must precede @raw_string: override_id picks the first match on equal ranges,
; so non-empty raw/ANSI-C strings resolve to @string while empty ''/$'' fall through.
((raw_string) @string
  (#not-eq? @string "''"))

((ansi_c_string) @string
  (#not-eq? @string "$''"))

; Inside double-quoted `${...}`, single quotes are literal text rather than raw strings.
(string
  (expansion
    [
      (raw_string)
      (ansi_c_string)
    ] @string))

(string
  (expansion
    (concatenation
      [
        (raw_string)
        (ansi_c_string)
      ] @string)))

; Empty ''/$'' keep ' enabled for pair-deletion while disabling " autoclose inside them.
[
  (raw_string)
  (ansi_c_string)
] @raw_string

(command_substitution) @default
