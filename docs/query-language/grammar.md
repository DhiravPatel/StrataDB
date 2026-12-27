# StrataQL v0 grammar (normative)

Implementation: `crates/stratadb-query/src/parser.rs`. Anything not in this
grammar is rejected with `invalid_input` and the place of the mistake
([Error messages](#error-messages)). Keywords are case-insensitive. `--` starts
a comment to end of line.

```ebnf
statement   = [ "EXPLAIN" [ "ANALYZE" ] ] query [ ";" ] ;
query       = "SELECT" [ "DISTINCT" ] ( "*" | item { "," item } )
              "FROM" table
              [ "WHERE" expr ]
              [ "GROUP" "BY" key { "," key } ]
              [ "HAVING" expr ]                       (* may use aliases *)
              [ "ORDER" "BY" order { "," order } ]
              [ "LIMIT" integer ] ;
table       = "logs" | "system" "." ( "query_log" | "build_info" | "parts"
            | "snapshots" | "workload_stats" | "metrics" | "columns" ) ;
item        = expr [ "AS" ident ] ;
key         = expr | integer | alias ;
order       = ( expr | integer | alias ) [ "ASC" | "DESC" ] ;
alias       = ident ;                                 (* of the select list *)
expr        = and { "OR" and } ;
and         = not { "AND" not } ;
not         = "NOT" not | predicate ;
predicate   = primary [ cmp primary
                      | "IS" [ "NOT" ] ( "NULL" | "MISSING" )
                      | [ "NOT" ] "BETWEEN" primary "AND" primary
                      | [ "NOT" ] "IN" "(" literal { "," literal } ")"
                      | [ "NOT" ] ( "LIKE" | "ILIKE" ) string ] ;
cmp         = "=" | "==" | "!=" | "<>" | "<" | "<=" | ">" | ">=" ;
primary     = literal | column | aggregate | bucket | "(" expr ")" ;
literal     = string | [ "-" ] number | "TRUE" | "FALSE" | "NULL"
            | "TIMESTAMP" string ;
column      = canonical | ( "attributes" | "resource_attributes" ) "[" string "]" ;
canonical   = "event_time" | "ingest_time" | "service" | "severity"
            | "severity_number" | "severity_text" | "body" | "trace_id"
            | "span_id" | "event_id" | "tenant_id" | "schema_version"
            | "attributes" | "resource_attributes" ;
            (* of logs and system.query_log; in the other tables `column` is one
               of the columns listed in system-tables.md, and nothing else *)
aggregate   = "COUNT" "(" ( "*" | [ "DISTINCT" ] expr ) ")"
            | ( "MIN" | "MAX" | "SUM" | "AVG" | "APPROX_COUNT_DISTINCT" ) "(" expr ")"
            | "APPROX_QUANTILE" "(" expr "," number ")"     (* 0 ≤ number ≤ 1 *)
            | "APPROX_TOP_K" "(" expr "," integer ")" ;     (* 1 ≤ integer ≤ 1000 *)
bucket      = "time_bucket" "(" "INTERVAL" string "," expr ")" ;
string      = "'" { char | "''" } "'" ;
```

Names:
- `ident` is a letter or `_`, then letters, digits and `_`; or any text in
  double quotes. A keyword needs the quotes.
- Names of tables and columns are case-insensitive. The names in a query are the
  columns of the table in its `FROM`, also those before `FROM`
  ([system tables](system-tables.md)).
- `DISTINCT`, `HAVING` and `BETWEEN` are keywords since ADR-0074. An alias with
  one of these names still works in `ORDER BY` without quotes; elsewhere it
  needs them.
- In `GROUP BY` and `ORDER BY` a bare integer is the position of a select item,
  from 1. `(1)` and `-1` are constants.
- A name that is both a column and an alias is the column
  ([semantics](semantics.md#aliases-and-positions)).

The `AND` of a `BETWEEN` belongs to it: `a BETWEEN 1 AND 2 AND b = 3` is
`(a BETWEEN 1 AND 2) AND b = 3`. A bound is a `primary`, so a condition as a
bound needs parentheses.

`TIMESTAMP` strings are RFC 3339; without a zone designator they are UTC.
`INTERVAL` strings are `<positive integer> <unit>` with units
`ns, us, ms, s|second(s), m|min|minute(s), h|hour(s), d|day(s)`.

Limits (defaults, `ParseLimits`). A query over one is rejected with
`invalid_input` and a message that names the limit:
- query text ≤ 64 KiB;
- expression nesting ≤ 64. The expression itself is one level; every
  parenthesised expression, function argument and `NOT` inside another is one
  more. The items of an `AND`/`OR` chain or an `IN` list are not nested in each
  other, so only the size of the query limits the length of a chain. The bounds
  of a `BETWEEN` are one level more than the `BETWEEN`;
- the value before a `BETWEEN` contains no other `BETWEEN`, as in
  `(a BETWEEN 1 AND 2) BETWEEN …`. It is written out twice, and nested copies
  would double at every level;
- `IN` list ≤ 10 000 items;
- `LIKE`/`ILIKE` between two constants: length of the text times
  length of the pattern ≤ 1 048 576 (in bytes), because such a condition is decided while the query is planned.

These limits keep every query far from the end of a thread's stack, which would
end the server (`crates/stratadb-query/tests/deep_queries.rs`).

Not supported (rejected): joins, subqueries, arithmetic, `OFFSET`, window
functions, regex, functions other than those listed, any statement other than
`SELECT`/`EXPLAIN`.

## Error messages
A query that does not follow the grammar is answered with the kind
`invalid_input` and a message of this form:

```
invalid_input: syntax error at offset 17 (line 2, column 3): unknown column `sevrity`; did you mean `severity`?
```

- **`offset`** counts bytes from the start of the query, from 0. This part of
  the text is stable: programs can read the number after `at offset`.
- **`line` and `column`** count from 1; a column is a character.
- The place is the start of the token that is wrong, or the end of the query
  when something is missing there.
- The token is shown as written, cut to 40 characters. No message holds more of
  the query than such short pieces, and none grows with it.
- A suggestion names a keyword, column, alias or function that differs in few
  letters. It is a guess and never changes what runs.

Some rules are checked after parsing: a column outside `GROUP BY`, a comparison
of a column with the wrong type, a position in `ORDER BY` out of range. These
messages name the part that is wrong, but no place.
