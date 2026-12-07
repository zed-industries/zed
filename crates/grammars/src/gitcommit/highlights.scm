(subject) @markup.heading

[
  (comment)
  (generated_comment)
] @comment

(title) @tag

(filepath) @string.special.path

((branch) @string.special.symbol
  (#not-match? @string.special.symbol "^[0-9a-f]{7,40}$"))

((branch) @constant
  (#match? @constant "^[0-9a-f]{7,40}$"))

(new) @diff.plus

(deleted) @diff.minus

[
  (modified)
  (typechange)
] @diff.delta

(renamed) @diff.delta.moved

(token) @variable.other.member

((trailer
  (value) @markup.link.url)
  (#match? @markup.link.url "^#[0-9]+$"))

((trailer
  (value) @string)
  (#not-match? @string "^#[0-9]+$"))

(breaking_change
  (value) @string)

[
  ":"
  (arrow)
  (scissor)
] @punctuation.delimiter
