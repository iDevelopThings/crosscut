Two repositories the indexer tests copy and commit. Both define `Widget`, in different files
and bytes, so their bases differ and a lookup in one can be checked against the other.

`cases.json` names, for the tests, which files they edit, the bytes in `edits/` they write,
and where each scenario's `Widget` definitions are, so no test names a language's files.

`definition` is how the freshness tests define a new name: a file with that extension holding
`text` with `{name}` replaced. Its language is `second_source`'s, which those tests also redefine.

`members` are repo-a's definitions that `members_prefix` finds, each with its qualified name
and the lines, numbered from 1, of its name and body.

`edits/broken-source` defines a `Widget` after a member the parser cannot read, for the search
tests' parse-error gap. `unusable_extension` names the extension whose rules one search test
makes unusable.
