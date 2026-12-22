use crate::error::{Result, ToolkitError};
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Write-permission guard
//
// `authorise` tokenises the SQL, so comments, strings, quoted identifiers and
// whitespace can neither hide a write nor look like one. It fails closed:
// statements it doesn't recognise are denied.
//
// It is a safety net against mistakes, not the security boundary. The database
// login's own permissions are the boundary, above all on SQL Server, which has
// no read-only session mode.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dialect {
    Mssql,
    Postgres,
    Databricks,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Unquoted word: a keyword or identifier.
    Word(String),
    /// Quoted identifier, never a keyword.
    Quoted(String),
    /// String or number.
    Literal,
    Sym(char),
}

impl Tok {
    fn is(&self, keyword: &str) -> bool {
        matches!(self, Tok::Word(w) if w.eq_ignore_ascii_case(keyword))
    }

    fn is_any(&self, keywords: &[&str]) -> bool {
        keywords.iter().any(|k| self.is(k))
    }

    fn ident(&self) -> Option<&str> {
        match self {
            Tok::Word(s) | Tok::Quoted(s) => Some(s),
            _ => None,
        }
    }
}

fn denied(what: impl std::fmt::Display) -> ToolkitError {
    ToolkitError::write_denied(format!("{what} is not allowed on this connection"))
}

fn tokenize(sql: &str, dialect: Dialect) -> Result<Vec<Tok>> {
    use Dialect::*;
    let c: Vec<char> = sql.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let word_start =
        |ch: char| ch.is_alphabetic() || ch == '_' || (dialect == Mssql && matches!(ch, '@' | '#'));
    let word_char = |ch: char| word_start(ch) || ch.is_alphanumeric() || ch == '$';
    // Databases disagree on whether a lone CR ends a comment, so refuse it.
    if (0..c.len()).any(|i| at(i) == '\0' || (at(i) == '\r' && at(i + 1) != '\n')) {
        return Err(denied("a stray control character"));
    }

    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && at(i + 1) == '-' {
            while i < c.len() && c[i] != '\n' {
                // Spark continues a line comment after a trailing backslash.
                i += if dialect == Databricks && ch_pair(&c, i, '\\', '\n') {
                    2
                } else {
                    1
                };
            }
        } else if ch == '/' && at(i + 1) == '*' {
            // All three dialects nest block comments.
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                if i >= c.len() {
                    return Err(denied("an unterminated comment"));
                } else if ch_pair(&c, i, '/', '*') {
                    depth += 1;
                    i += 2;
                } else if ch_pair(&c, i, '*', '/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if ch == '\'' || ch == '"' || (ch == '`' && dialect == Databricks) {
            let is_string = ch == '\'' || (ch == '"' && dialect == Databricks);
            let prefix = |p: char| {
                i > 0 && c[i - 1].eq_ignore_ascii_case(&p) && (i < 2 || !word_char(c[i - 2]))
            };
            let backslash = is_string
                && match dialect {
                    Mssql => false,
                    Postgres => prefix('e'),
                    Databricks => !prefix('r'),
                };
            let (text, next) = quoted(&c, i + 1, ch, backslash)?;
            out.push(if is_string {
                Tok::Literal
            } else {
                Tok::Quoted(text)
            });
            i = next;
        } else if ch == '[' && dialect == Mssql {
            let (text, next) = quoted(&c, i + 1, ']', false)?;
            out.push(Tok::Quoted(text));
            i = next;
        } else if let Some(tag_len) = (ch == '$' && dialect == Postgres)
            .then(|| dollar_tag(&c, i))
            .flatten()
        {
            let tag = &c[i..i + tag_len];
            let body = i + tag_len;
            let end = (body..c.len())
                .find(|&k| c[k..].starts_with(tag))
                .ok_or_else(|| denied("an unterminated string"))?;
            out.push(Tok::Literal);
            i = end + tag_len;
        } else if ch.is_ascii_digit() {
            // T-SQL ends a number at the first character that can't extend it, so
            // `1DELETE` is `1` then `DELETE`.
            i += 1;
            if ch == '0' && matches!(at(i), 'x' | 'X') {
                i += 1;
                while at(i).is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while at(i).is_ascii_digit() || at(i) == '.' {
                    i += 1;
                }
                if matches!(at(i), 'e' | 'E') {
                    i += 1;
                    if matches!(at(i), '+' | '-') && at(i + 1).is_ascii_digit() {
                        i += 1;
                    }
                    while at(i).is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            out.push(Tok::Literal);
        } else if word_start(ch) {
            let start = i;
            while i < c.len() && word_char(c[i]) {
                i += 1;
            }
            out.push(Tok::Word(c[start..i].iter().collect()));
        } else {
            out.push(Tok::Sym(ch));
            i += 1;
        }
    }
    Ok(out)
}

fn ch_pair(c: &[char], i: usize, a: char, b: char) -> bool {
    c.get(i) == Some(&a) && c.get(i + 1) == Some(&b)
}

/// Read up to the closing quote, honouring doubled quotes and, if `backslash`,
/// backslash escapes. Returns the text and the index after the closing quote.
fn quoted(c: &[char], mut i: usize, close: char, backslash: bool) -> Result<(String, usize)> {
    let mut text = String::new();
    while i < c.len() {
        if backslash && c[i] == '\\' {
            i += 2;
        } else if c[i] != close {
            text.push(c[i]);
            i += 1;
        } else if c.get(i + 1) == Some(&close) {
            text.push(close);
            i += 2;
        } else {
            return Ok((text, i + 1));
        }
    }
    Err(denied("an unterminated string"))
}

/// Length of a Postgres dollar-quote tag (`$$`, `$tag$`) starting at `i`.
fn dollar_tag(c: &[char], i: usize) -> Option<usize> {
    let len = c[i + 1..].iter().position(|&ch| ch == '$')?;
    let tag = &c[i + 1..i + 1 + len];
    let valid = tag.iter().all(|ch| ch.is_alphanumeric() || *ch == '_')
        && !tag.first().is_some_and(char::is_ascii_digit);
    valid.then_some(len + 2)
}

/// Keywords that may begin a statement which only reads.
fn read_starts(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Mssql => &[
            "SELECT",
            "WITH",
            "DECLARE",
            "SET",
            "IF",
            "ELSE",
            "WHILE",
            "BEGIN",
            "END",
            "PRINT",
            "USE",
            "RETURN",
            "COMMIT",
            "ROLLBACK",
            "SAVE",
            "OPEN",
            "FETCH",
            "CLOSE",
            "DEALLOCATE",
        ],
        Dialect::Postgres => &["SELECT", "WITH", "SHOW", "EXPLAIN", "VALUES", "TABLE"],
        Dialect::Databricks => &[
            "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES", "TABLE", "FROM",
            "LIST", "USE", "SET",
        ],
    }
}

/// Keywords whose target is parsed and checked against the allowlist.
const WRITE_STARTS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "CREATE", "ALTER", "DROP", "EXEC", "EXECUTE",
];

/// T-SQL statements need no separator, so these are refused wherever they
/// appear. All are reserved words: a column with such a name must be quoted.
const MSSQL_REFUSED: &[&str] = &[
    "GRANT",
    "REVOKE",
    "DENY",
    "BACKUP",
    "RESTORE",
    "DBCC",
    "KILL",
    "SHUTDOWN",
    "BULK",
    "RECONFIGURE",
    "WRITETEXT",
    "UPDATETEXT",
    "TRIGGER",
    "WAITFOR",
    "SETUSER",
    "CHECKPOINT",
    "DUMP",
    "LOAD",
    // These run SQL on another server or read server files.
    "OPENQUERY",
    "OPENROWSET",
    "OPENDATASOURCE",
];

/// Words that can come directly before a table or column reference. An
/// identifier after anything else is taken to be an alias.
const BEFORE_REFERENCE: &[&str] = &[
    "FROM",
    "JOIN",
    "INTO",
    "UPDATE",
    "DELETE",
    "INSERT",
    "MERGE",
    "TABLE",
    "ONLY",
    "OVERWRITE",
    "TRUNCATE",
    "USING",
    "APPLY",
    "SELECT",
    "DISTINCT",
    "ALL",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "ON",
    "BY",
    "SET",
    "IN",
    "LIKE",
    "BETWEEN",
    "IS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "HAVING",
    "EXISTS",
];

/// A possibly qualified object name, lowercased.
type Name = Vec<String>;

struct Scan<'a> {
    toks: &'a [Tok],
    dialect: Dialect,
    targets: Vec<Name>,
}

impl Scan<'_> {
    fn is(&self, i: usize, keyword: &str) -> bool {
        self.toks.get(i).is_some_and(|t| t.is(keyword))
    }

    fn is_any(&self, i: usize, keywords: &[&str]) -> bool {
        self.toks.get(i).is_some_and(|t| t.is_any(keywords))
    }

    fn prev_is(&self, i: usize, keyword: &str) -> bool {
        i > 0 && self.is(i - 1, keyword)
    }

    fn sym(&self, i: usize, ch: char) -> bool {
        self.toks.get(i) == Some(&Tok::Sym(ch))
    }

    fn skip(&self, mut i: usize, keywords: &[&str]) -> usize {
        while self.is_any(i, keywords) {
            i += 1;
        }
        i
    }

    /// Skip `TOP n`, `TOP (expr)` and a following `PERCENT`.
    fn skip_top(&self, i: usize) -> usize {
        if self.dialect != Dialect::Mssql || !self.is(i, "TOP") {
            return i;
        }
        let mut j = i + 1;
        if self.sym(j, '(') {
            let mut depth = 0;
            while j < self.toks.len() {
                depth += self.sym(j, '(') as i32 - self.sym(j, ')') as i32;
                j += 1;
                if depth == 0 {
                    break;
                }
            }
        } else {
            j += 1;
        }
        self.skip(j, &["PERCENT"])
    }

    /// Parse a dotted name at `i`; returns it with the index after it.
    fn name(&self, verb: &str, i: usize) -> Result<(Name, usize)> {
        let mut parts = Vec::new();
        let mut j = i;
        loop {
            match self.toks.get(j).and_then(Tok::ident) {
                Some(s) => {
                    parts.push(s.to_lowercase());
                    j += 1;
                }
                // `db..table`
                None if !parts.is_empty() && self.sym(j, '.') => parts.push(String::new()),
                None => return Err(denied(format!("this form of {verb}"))),
            }
            if !self.sym(j, '.') {
                return Ok((parts, j));
            }
            j += 1;
        }
    }

    /// Table variables and local temp tables vanish with the connection.
    fn is_temp(&self, name: &Name) -> bool {
        let last = name.last().map_or("", String::as_str);
        self.dialect == Dialect::Mssql
            && (name.len() == 1 || name[0] == "tempdb")
            && (last.starts_with('@') || (last.starts_with('#') && !last.starts_with("##")))
    }

    /// Record the target of an INSERT/UPDATE/DELETE/MERGE at `i`.
    fn row_target(&mut self, verb: &str, i: usize) -> Result<()> {
        let (name, _) = self.name(verb, i)?;
        // `UPDATE orders ... FROM users orders` writes to users, so a bare target
        // must not also be an alias or CTE name. Neither can start with `@`.
        if name.len() == 1 && !name[0].starts_with('@') && self.is_alias(&name[0], i) {
            return Err(ToolkitError::write_denied(format!(
                "write target '{}' is an alias or CTE; name the table itself after {verb}",
                name[0]
            )));
        }
        if !self.is_temp(&name) {
            self.targets.push(name);
        }
        Ok(())
    }

    fn is_alias(&self, name: &str, target: usize) -> bool {
        (0..self.toks.len())
            .filter(|&k| k != target)
            .filter(|&k| {
                self.toks[k]
                    .ident()
                    .is_some_and(|s| s.to_lowercase() == name)
            })
            .any(|k| {
                let Some(prev) = k.checked_sub(1).map(|p| &self.toks[p]) else {
                    return false;
                };
                let defines_cte = self.is(k + 1, "AS") || self.sym(k + 1, '(');
                match prev {
                    Tok::Sym(')') | Tok::Quoted(_) | Tok::Literal => true,
                    Tok::Sym(',') => defines_cte,
                    Tok::Sym(_) => false,
                    Tok::Word(_) => !prev.is_any(BEFORE_REFERENCE),
                }
            })
    }

    /// Record the target(s) of CREATE/ALTER/DROP at `i`. Returns true for tables.
    fn ddl(&mut self, verb: &str, i: usize) -> Result<bool> {
        let j = self.skip(
            i + 1,
            &[
                "OR",
                "ALTER",
                "REPLACE",
                "TEMP",
                "TEMPORARY",
                "GLOBAL",
                "EXTERNAL",
                "UNLOGGED",
                "MATERIALIZED",
                "UNIQUE",
                "CLUSTERED",
                "NONCLUSTERED",
                "COLUMNSTORE",
            ],
        );
        const KINDS: &[&str] = &[
            "TABLE",
            "VIEW",
            "INDEX",
            "PROCEDURE",
            "PROC",
            "FUNCTION",
            "SCHEMA",
            "DATABASE",
        ];
        if !self.is_any(j, KINDS) {
            let kind = self.toks.get(j).and_then(Tok::ident).unwrap_or("");
            return Err(denied(format!("{verb} {}", kind.to_uppercase())));
        }
        let mut k = j + 1;
        loop {
            k = self.skip(k, &["CONCURRENTLY", "IF", "NOT", "EXISTS", "ONLY"]);
            let mut name = Vec::new();
            if !(self.is(j, "INDEX") && self.is(k, "ON")) {
                (name, k) = self.name(verb, k)?;
            }
            // An index is authorised by the table it belongs to, where given.
            if self.is(j, "INDEX") && self.is(k, "ON") {
                k = self.skip(k + 1, &["ONLY"]);
                (name, k) = self.name(verb, k)?;
            }
            if !self.is_temp(&name) {
                self.targets.push(name);
            }
            // DROP TABLE a, b
            if verb != "DROP" || !self.sym(k, ',') {
                return Ok(self.is(j, "TABLE"));
            }
            k += 1;
        }
    }

    fn run(&mut self) -> Result<()> {
        let mssql = self.dialect == Dialect::Mssql;
        let mut start = true;
        let mut in_merge = false;
        let mut in_table_ddl = false;

        for i in 0..self.toks.len() {
            let word = match &self.toks[i] {
                Tok::Sym(';') => {
                    (start, in_merge, in_table_ddl) = (true, false, false);
                    continue;
                }
                Tok::Sym('(') if start => continue,
                Tok::Word(w) => w.to_ascii_uppercase(),
                _ if start => return Err(denied("this statement")),
                _ => continue,
            };
            let word = word.as_str();
            if start {
                start = false;
                if !read_starts(self.dialect).contains(&word) && !WRITE_STARTS.contains(&word) {
                    // On SQL Server this includes a bare procedure name, which
                    // runs the procedure without EXEC.
                    return Err(denied(format!("a statement starting with '{word}'")));
                }
            }
            // Outside T-SQL these words are not all reserved, so `t.update` and
            // `x AS update` are ordinary names.
            if !mssql && i > 0 && (self.sym(i - 1, '.') || self.is(i - 1, "AS")) {
                continue;
            }
            if mssql {
                self.check_mssql(word, i)?;
            }

            let merge_action = in_merge && self.prev_is(i, "THEN");
            // ON DELETE CASCADE, ON UPDATE NO ACTION
            let fk_action = in_table_ddl && self.prev_is(i, "ON");
            match word {
                "INSERT" if merge_action => {}
                "INSERT" => {
                    let j = self.skip_top(i + 1);
                    if self.is(j, "OVERWRITE") {
                        self.row_target(word, self.skip(j + 1, &["INTO", "TABLE"]))?;
                    } else if !self.is(j, "INTO") {
                        self.row_target(word, j)?;
                    }
                }
                // INSERT INTO, MERGE INTO, SELECT ... INTO, OUTPUT ... INTO
                "INTO" => self.row_target(
                    word,
                    self.skip(i + 1, &["TEMP", "TEMPORARY", "UNLOGGED", "TABLE"]),
                )?,
                "UPDATE" if merge_action || fk_action => {}
                // INSERT ... ON CONFLICT DO UPDATE SET, on the INSERT's own table
                "UPDATE" if self.prev_is(i, "DO") && self.is(i + 1, "SET") => {}
                "UPDATE" => self.row_target(word, self.skip(self.skip_top(i + 1), &["ONLY"]))?,
                "DELETE" if merge_action || fk_action => {}
                "DELETE" => {
                    self.row_target(word, self.skip(self.skip_top(i + 1), &["FROM", "ONLY"]))?
                }
                // Join hints: INNER MERGE JOIN, OPTION (MERGE JOIN)
                "MERGE" if mssql && self.is_any(i + 1, &["JOIN", "UNION"]) => {}
                "MERGE" => {
                    in_merge = true;
                    let j = self.skip(self.skip_top(i + 1), &["WITH", "SCHEMA", "EVOLUTION"]);
                    if !self.is(j, "INTO") {
                        self.row_target(word, j)?;
                    }
                }
                // trunc-style functions exist outside T-SQL
                "TRUNCATE" if !mssql && self.sym(i + 1, '(') => {}
                "TRUNCATE" => {
                    let mut j = self.skip(i + 1, &["TABLE", "ONLY"]);
                    loop {
                        let (name, next) = self.name(word, j)?;
                        if !self.is_temp(&name) {
                            self.targets.push(name);
                        }
                        if !self.sym(next, ',') {
                            break;
                        }
                        j = next + 1;
                    }
                }
                "ALTER" if self.prev_is(i, "OR") => {}
                "ALTER" | "DROP"
                    if in_table_ddl
                        && self.is_any(
                            i + 1,
                            &[
                                "COLUMN",
                                "COLUMNS",
                                "CONSTRAINT",
                                "PARTITION",
                                "DEFAULT",
                                "NOT",
                            ],
                        ) => {}
                "CREATE" | "ALTER" | "DROP" => in_table_ddl = self.ddl(word, i)?,
                // Moves rows into a second table that isn't checked here.
                "SWITCH" if mssql && in_table_ddl => return Err(denied("ALTER TABLE SWITCH")),
                "EXEC" | "EXECUTE" => {
                    let is_var = |k: usize| matches!(self.toks.get(k), Some(Tok::Word(w)) if w.starts_with('@'));
                    let mut j = i + 1;
                    if is_var(j) && self.sym(j + 1, '=') {
                        j += 2;
                    }
                    if is_var(j) || self.is(j, "AS") {
                        return Err(denied(format!("this form of {word}")));
                    }
                    let (name, _) = self.name(word, j)?;
                    self.targets.push(name);
                }
                _ => {}
            }
        }

        // USE changes what an unqualified name means.
        let switches_db = (0..self.toks.len())
            .any(|i| self.is(i, "USE") && !self.is_any(i + 1, &["HINT", "PLAN"]));
        if switches_db && !self.targets.is_empty() {
            return Err(denied("USE together with a write"));
        }
        Ok(())
    }

    fn check_mssql(&self, word: &str, i: usize) -> Result<()> {
        if MSSQL_REFUSED.contains(&word) {
            return Err(denied(word));
        }
        // Service Broker verbs and sequences are not reserved words, so these are
        // matched by shape.
        let broker = match word {
            "SEND" => self.is(i + 1, "ON") && self.is(i + 2, "CONVERSATION"),
            "RECEIVE" => self.sym(i + 1, '*') || self.is(i + 1, "TOP"),
            "MOVE" | "GET" | "END" => self.is(i + 1, "CONVERSATION"),
            "BEGIN" => self.is_any(i + 1, &["CONVERSATION", "DIALOG"]),
            "NEXT" => self.is(i + 1, "VALUE") && self.is(i + 2, "FOR"),
            _ => false,
        };
        if broker {
            return Err(denied(word));
        }
        Ok(())
    }
}

/// Check every write in `sql` against `writable_tables` and return the names of
/// the objects written to (empty for a read). Fails if any target is not listed
/// or any statement isn't recognised.
///
/// An allowlist entry may be qualified. Whatever qualifiers both sides give must
/// match, so `sales.orders` does not permit `hr.orders`. On SQL Server, a write
/// that names another database or server needs an equally qualified entry.
pub fn authorise(
    sql: &str,
    dialect: Dialect,
    writable_tables: Option<&Vec<String>>,
) -> Result<Vec<String>> {
    let toks = tokenize(sql, dialect)?;
    let mut scan = Scan {
        toks: &toks,
        dialect,
        targets: Vec::new(),
    };
    scan.run()?;

    let allowed: Vec<Name> = writable_tables
        .into_iter()
        .flatten()
        .map(|entry| {
            entry
                .split('.')
                .map(|p| p.trim_matches(['[', ']', '"', '`']).to_lowercase())
                .collect()
        })
        .collect();
    for target in &scan.targets {
        let permitted = allowed.iter().any(|entry| {
            let exact = dialect == Dialect::Mssql && target.len() > 2;
            (!exact || entry.len() == target.len())
                && entry
                    .iter()
                    .rev()
                    .zip(target.iter().rev())
                    .all(|(a, b)| a == b)
        });
        if !permitted {
            return Err(ToolkitError::write_denied(format!(
                "write to '{}' denied",
                target.join(".")
            )));
        }
    }
    Ok(scan.targets.iter().map(|t| t.join(".")).collect())
}

// ---------------------------------------------------------------------------
// Shared response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct QueryResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub count: usize,
}

impl QueryResponse {
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        let count = rows.len();
        Self {
            columns,
            rows,
            count,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::Dialect::*;
    use super::*;

    fn check(sql: &str, dialect: Dialect, list: &[&str]) -> Result<Vec<String>> {
        let list: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        authorise(sql, dialect, Some(&list))
    }

    #[track_caller]
    fn assert_denied(sql: &str, dialect: Dialect, list: &[&str]) {
        match check(sql, dialect, list) {
            Err(ToolkitError::WriteDenied(_)) => {}
            other => panic!("expected {sql:?} to be denied, got {other:?}"),
        }
    }

    #[track_caller]
    fn assert_read(sql: &str, dialect: Dialect) {
        match authorise(sql, dialect, None) {
            Ok(t) if t.is_empty() => {}
            other => panic!("expected {sql:?} to be a read, got {other:?}"),
        }
    }

    #[test]
    fn mssql_writes_are_denied_on_a_read_only_connection() {
        for sql in [
            "DELETE FROM orders",
            "DELETE orders WHERE id=1",
            "DELETE\nFROM orders",
            "DELETE/**/orders",
            "DELETE o FROM orders o JOIN x ON 1=1",
            "DELETE TOP (10) FROM orders",
            "UPDATE\n  orders SET x=1",
            "UPDATE\torders SET x=1",
            "UPDATE\u{a0}orders SET x=1",
            "UPDATE STATISTICS orders",
            "INSERT orders VALUES (1)",
            "INSERT\r\nINTO orders VALUES (1)",
            "MERGE orders USING s ON 1=1 WHEN MATCHED THEN DELETE;",
            "SELECT * INTO backup_t FROM orders",
            "SELECT * INTO ##shared FROM orders",
            "TRUNCATE\nTABLE orders",
            "DROP\nTABLE orders",
            "sp_rename 'a','b'",
            "[sp_rename] 'a','b'",
            "EXEC('DROP TABLE x')",
            "EXEC\nsp_x",
            "DECLARE @p sysname = 'x'; EXEC @p",
            "EXECUTE AS LOGIN = 'sa'",
            "DROP LOGIN bob",
            "DISABLE TRIGGER t ON orders",
            "GRANT CONTROL TO bob",
            "BACKUP DATABASE x TO DISK='nul'",
            "CREATE OR ALTER PROCEDURE p AS SELECT 1",
            "CREATE UNIQUE INDEX i ON t(x)",
            "DBCC SHRINKDATABASE(x)",
            "KILL 55",
            "SHUTDOWN",
            "SELECT * FROM OPENQUERY(srv, 'DELETE FROM t')",
            "SELECT NEXT VALUE FOR seq",
            "WAITFOR (RECEIVE * FROM q)",
            "WITH c AS (SELECT * FROM orders) DELETE FROM c",
            // Statements need no separator, and numbers end where they stop parsing.
            "SELECT 1 DELETE orders",
            "SELECT 1DELETE orders",
            "SELECT 0xINSERT orders VALUES (1)",
            "SELECT 1eDELETE orders",
            "SELECT 1.DELETE orders",
            "SELECT $DELETE orders",
            // Quoting and comments that try to hide what follows.
            "SELECT 'it''s' DELETE orders",
            "SELECT '\\' DELETE orders --'",
            "SELECT [a]]b] DELETE orders",
            "SELECT \"'\" DELETE orders --'",
            "/* /* */ */ DELETE orders",
            "-- x\nDELETE orders",
            "-- x\rDELETE orders",
            "SELECT 'unterminated",
            "/* unterminated",
        ] {
            assert_denied(sql, Mssql, &[]);
        }
    }

    #[test]
    fn mssql_reads_are_allowed() {
        for sql in [
            "SELECT * FROM orders WHERE id = 1",
            "SELECT LastUpdate, id FROM orders",
            "SELECT LastUpdate FROM orders",
            "SELECT * FROM log WHERE msg LIKE '%UPDATE %' OR msg = 'DROP TABLE x'",
            "SELECT 1 -- then update later",
            "SELECT /* delete from */ 1",
            "SELECT [Update], [Delete], \"Insert\" FROM t",
            "SELECT created_at, is_deleted, executed FROM dbo.t WITH (NOLOCK)",
            ";WITH c AS (SELECT 1 AS x) SELECT * FROM c",
            "(SELECT 1) UNION (SELECT 2)",
            "DECLARE @d date = '2026-01-01'; SELECT TOP 5 * FROM t WHERE d > @d ORDER BY d",
            "SELECT * INTO #tmp FROM orders; UPDATE #tmp SET x = 1; SELECT * FROM #tmp; DROP TABLE #tmp",
            "DECLARE @t TABLE (id int); INSERT INTO @t SELECT id FROM orders; SELECT * FROM @t",
            "SELECT * FROM a INNER MERGE JOIN b ON a.id = b.id OPTION (MERGE JOIN, USE HINT('X'))",
            "USE otherdb; SELECT 1",
            "IF EXISTS (SELECT 1 FROM t) SELECT 'yes' ELSE SELECT 'no'",
            "SELECT ünïcödé FROM café",
            "SELECT permission_name FROM fn_my_permissions(NULL,'DATABASE')",
            "SELECT send, receive, conversation, next FROM t",
            "SELECT -1e-5, 0xFF, $1.50, 1.5E+3",
        ] {
            assert_read(sql, Mssql);
        }
    }

    #[test]
    fn mssql_allowlisted_writes_name_every_target() {
        for (sql, want) in [
            ("UPDATE [dbo].[Orders] SET x = 1", vec!["dbo.orders"]),
            ("DELETE TOP (5) PERCENT FROM orders WHERE a IN (SELECT a FROM users)", vec!["orders"]),
            ("INSERT INTO orders (a) SELECT a FROM users", vec!["orders"]),
            ("UPDATE orders SET x = u.x FROM orders JOIN users u ON u.id = orders.id", vec!["orders"]),
            (
                "MERGE INTO orders AS t USING users AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1 \
                 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id) WHEN NOT MATCHED BY SOURCE THEN DELETE;",
                vec!["orders"],
            ),
            ("CREATE TABLE orders (id int REFERENCES u(id) ON DELETE CASCADE ON UPDATE NO ACTION)", vec!["orders"]),
            ("ALTER TABLE orders DROP COLUMN x", vec!["orders"]),
            ("CREATE INDEX ix ON dbo.orders (x)", vec!["dbo.orders"]),
            ("BEGIN TRAN; UPDATE orders SET x = 1; COMMIT", vec!["orders"]),
            ("DECLARE @rc int; EXEC @rc = dbo.refresh_orders", vec!["dbo.refresh_orders"]),
        ] {
            assert_eq!(check(sql, Mssql, &["orders", "refresh_orders"]).unwrap(), want, "{sql}");
        }
    }

    #[test]
    fn mssql_allowlist_cannot_be_borrowed_by_another_table() {
        for sql in [
            "UPDATE orders SET x=1; DELETE users",
            "INSERT INTO orders VALUES (1) DELETE users",
            "DROP TABLE orders, users",
            "UPDATE archive.hr.orders SET x=1",
            "UPDATE archive..orders SET x=1",
            "USE archive; UPDATE orders SET x=1",
            // `orders` here is another name for users.
            "UPDATE orders SET x=1 FROM users orders",
            "UPDATE orders SET x=1 FROM users AS orders",
            "UPDATE orders SET x=1 FROM users AS [orders]",
            "DELETE orders FROM dbo.fn(1) orders",
            "WITH orders AS (SELECT * FROM users) UPDATE orders SET x=1",
            "WITH a AS (SELECT 1 x), orders (id) AS (SELECT id FROM users) DELETE FROM orders",
            "UPDATE #t SET x=1 FROM users #t",
            "INSERT INTO orders OUTPUT inserted.id INTO audit VALUES (1)",
            "ALTER TABLE orders SWITCH TO users",
        ] {
            assert_denied(sql, Mssql, &["orders"]);
        }
        assert_denied("UPDATE hr.orders SET x=1", Mssql, &["sales.orders"]);
        assert!(check(
            "UPDATE archive.hr.orders SET x=1",
            Mssql,
            &["archive.hr.orders"]
        )
        .is_ok());
    }

    #[test]
    fn postgres() {
        for sql in [
            "SELECT 1 -- delete from x",
            "SELECT $$ DELETE FROM x $$, $a$ it's $a$",
            "SELECT E'it\\'s', 'a' FROM \"update\"",
            "SELECT t.update, x AS delete FROM t",
            "EXPLAIN SELECT 1",
        ] {
            assert_read(sql, Postgres);
        }
        for sql in [
            "WITH d AS (DELETE FROM users RETURNING *) SELECT * FROM d",
            "SELECT * INTO copy FROM users",
            "SELECT E'\\'' ; DELETE FROM users --'",
            "EXPLAIN ANALYZE DELETE FROM users",
            "DO $$ BEGIN DELETE FROM users; END $$",
            "CALL p()",
            "COPY users FROM STDIN",
        ] {
            assert_denied(sql, Postgres, &["orders"]);
        }
        let upsert = "INSERT INTO orders VALUES (1) ON CONFLICT (id) DO UPDATE SET x = 1";
        assert_eq!(check(upsert, Postgres, &["orders"]).unwrap(), ["orders"]);
    }

    #[test]
    fn databricks() {
        for sql in [
            "SHOW TABLES IN a.b",
            "DESCRIBE HISTORY a.b.c",
            "SELECT \"delete from x\", 'it\\'s', r'\\' FROM `a`.`b`",
        ] {
            assert_read(sql, Databricks);
        }
        for sql in [
            "CREATE OR REPLACE TABLE a.b.c AS SELECT 1",
            "INSERT OVERWRITE a.b.c SELECT 1",
            "INSERT OVERWRITE DIRECTORY '/x' SELECT 1",
            "MERGE WITH SCHEMA EVOLUTION INTO a.b.c USING s ON 1=1 WHEN MATCHED THEN UPDATE SET *",
            "COPY INTO a.b.c FROM '/x'",
            "VACUUM a.b.c",
            "OPTIMIZE a.b.c",
            "EXECUTE IMMEDIATE 'DROP TABLE x'",
            "SELECT r'\\' ; DROP TABLE x --'",
            "SELECT 1 -- \\\n ' \n ; DROP TABLE x --'",
        ] {
            assert_denied(sql, Databricks, &["ok"]);
        }
        // Existing configs list bare names for three-part tables.
        assert!(check(
            "CREATE OR REPLACE TABLE a.b.t AS SELECT 1",
            Databricks,
            &["t"]
        )
        .is_ok());
        assert_denied("DROP TABLE a.x.t", Databricks, &["b.t"]);
    }

    #[test]
    fn no_allowlist_denies_and_messages_name_the_target() {
        let err = authorise("DELETE FROM dbo.orders", Mssql, None).unwrap_err();
        assert_eq!(err.message(), "write to 'dbo.orders' denied");
    }
}
