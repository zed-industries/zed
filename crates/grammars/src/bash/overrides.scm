(comment) @comment.inclusive

(string) @string

; Keep empty ''/$'' unmatched so they inherit outer @string inside "${...}" at any
; nesting depth, while staying pair-deletable at top level and inside $(...).
((raw_string) @string
  (#not-eq? @string "''"))

((ansi_c_string) @string
  (#not-eq? @string "$''"))

(heredoc_body) @string

(command_substitution) @default
