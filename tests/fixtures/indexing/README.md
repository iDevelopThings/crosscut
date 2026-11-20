Two repositories the indexer tests copy and commit. Both define `Widget`, in different files
and bytes, so their bases differ and a lookup in one can be checked against the other.

`cases.json` names, for the tests, which files they edit, the bytes in `edits/` they write,
and where each scenario's `Widget` definitions are, so no test names a language's files.
