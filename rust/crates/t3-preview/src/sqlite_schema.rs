//! What a `CREATE TABLE` statement says about how its rows are stored.

pub struct Schema {
    pub columns: Vec<Column>,
    pub without_rowid: bool,
}

pub struct Column {
    pub name: String,
    /// Where the column is in a row's record.
    pub stored_at: usize,
    /// The column is another name for the row's id, which its record leaves empty.
    pub rowid: bool,
    /// Whole numbers in the column are stored as integers and read as reals.
    pub real: bool,
    /// Worked out on reading and not stored.
    pub computed: bool,
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// A bare word, a number or a symbol.
    Word(String),
    Quoted(String),
    Text(String),
}

impl Token {
    fn is(&self, word: &str) -> bool {
        matches!(self, Self::Word(own) if own.eq_ignore_ascii_case(word))
    }

    fn name(&self) -> &str {
        match self {
            Self::Word(name) | Self::Quoted(name) | Self::Text(name) => name,
        }
    }
}

fn tokens(sql: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '\'' | '"' | '`' | '[' => {
                let end = if c == '[' { ']' } else { c };
                let mut text = String::new();
                while let Some(next) = chars.next() {
                    if next == end && (c == '[' || chars.next_if_eq(&end).is_none()) {
                        break;
                    }
                    text.push(next);
                }
                tokens.push(if c == '\'' {
                    Token::Text(text)
                } else {
                    Token::Quoted(text)
                });
            }
            '-' if chars.peek() == Some(&'-') => while chars.next().is_some_and(|c| c != '\n') {},
            '/' if chars.next_if_eq(&'*').is_some() => {
                while let Some(c) = chars.next() {
                    if c == '*' && chars.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
            }
            c if c.is_alphanumeric() || matches!(c, '_' | '$' | '.') => {
                let mut word = c.to_string();
                while let Some(c) =
                    chars.next_if(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'))
                {
                    word.push(c);
                }
                tokens.push(Token::Word(word));
            }
            c => tokens.push(Token::Word(c.into())),
        }
    }
    tokens
}

/// The parts between the commas outside every parenthesis.
fn parts(tokens: &[Token]) -> Vec<&[Token]> {
    let mut depth = 0_usize;
    tokens
        .split(|token| {
            if token.is("(") {
                depth += 1;
            } else if token.is(")") {
                depth = depth.saturating_sub(1);
            }
            depth == 0 && token.is(",")
        })
        .filter(|part| !part.is_empty())
        .collect()
}

/// Where `words` stand next to each other, outside every parenthesis.
fn find(tokens: &[Token], words: &[&str]) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        if token.is("(") {
            depth += 1;
        } else if token.is(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && tokens.len() >= at + words.len()
            && words
                .iter()
                .zip(&tokens[at..])
                .all(|(word, token)| token.is(word))
        {
            return Some(at);
        }
    }
    None
}

/// `None` for a statement that lists no columns.
pub fn parse(sql: &str) -> Option<Schema> {
    let tokens = tokens(sql);
    let open = tokens.iter().position(|token| token.is("("))?;
    let mut depth = 0_usize;
    let close = tokens
        .iter()
        .enumerate()
        .skip(open)
        .find_map(|(at, token)| {
            if token.is("(") {
                depth += 1;
            } else if token.is(")") {
                depth -= 1;
            }
            (depth == 0).then_some(at)
        })?;
    let without_rowid = find(&tokens[close + 1..], &["WITHOUT", "ROWID"]).is_some();
    let mut columns: Vec<Column> = Vec::new();
    let mut integers = Vec::new();
    let mut key: Vec<String> = Vec::new();
    for part in parts(&tokens[open + 1..close]) {
        let constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
            .iter()
            .any(|word| part[0].is(word));
        let primary = find(part, &["PRIMARY", "KEY"]);
        if constraint {
            if let Some(at) = primary
                && let Some(list) = part.get(at + 3..part.len().saturating_sub(1))
            {
                key = parts(list)
                    .iter()
                    .map(|column| column[0].name().to_owned())
                    .collect();
            }
            continue;
        }
        let name = part[0].name().to_owned();
        let starts = [
            "CONSTRAINT",
            "PRIMARY",
            "NOT",
            "NULL",
            "UNIQUE",
            "CHECK",
            "DEFAULT",
            "COLLATE",
            "REFERENCES",
            "GENERATED",
            "AS",
        ];
        let kind_end = (1..part.len())
            .find(|at| starts.iter().any(|word| part[*at].is(word)))
            .unwrap_or(part.len());
        let kind = part[1..kind_end]
            .iter()
            .map(Token::name)
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        let has = |word: &str| kind.contains(word);
        let real = (has("REAL") || has("FLOA") || has("DOUB"))
            && !["INT", "CHAR", "CLOB", "TEXT", "BLOB"]
                .iter()
                .any(|word| has(word));
        let descending = primary.is_some_and(|at| part.get(at + 2).is_some_and(|t| t.is("DESC")));
        if primary.is_some() {
            key = vec![name.clone()];
        }
        if kind == "INTEGER" && !descending {
            integers.push(name.clone());
        }
        columns.push(Column {
            stored_at: 0,
            rowid: false,
            real,
            computed: find(part, &["AS"]).is_some() && find(part, &["STORED"]).is_none(),
            default: find(part, &["DEFAULT"]).and_then(|at| default(&part[at + 1..])),
            name,
        });
    }
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let mut order: Vec<usize> = Vec::new();
    if without_rowid {
        for name in &key {
            let column = columns.iter().position(|column| same(&column.name, name));
            order.extend(column.filter(|column| !order.contains(column)));
        }
    } else if let [name] = key.as_slice()
        && integers.iter().any(|integer| same(integer, name))
        && let Some(column) = columns.iter_mut().find(|column| same(&column.name, name))
    {
        column.rowid = true;
    }
    let stored = (0..columns.len()).filter(|at| !columns[*at].computed);
    let rest: Vec<usize> = stored.filter(|at| !order.contains(at)).collect();
    order.extend(rest);
    for (at, column) in order.into_iter().enumerate() {
        columns[column].stored_at = at;
    }
    (!columns.is_empty()).then_some(Schema {
        columns,
        without_rowid,
    })
}

fn default(tokens: &[Token]) -> Option<String> {
    Some(match tokens {
        [Token::Text(text) | Token::Quoted(text), ..] => text.clone(),
        [sign, Token::Word(number), ..] if sign.is("-") => format!("-{number}"),
        [sign, Token::Word(number), ..] if sign.is("+") => number.clone(),
        [Token::Word(word), ..] if word.eq_ignore_ascii_case("true") => "1".into(),
        [Token::Word(word), ..] if word.eq_ignore_ascii_case("false") => "0".into(),
        [Token::Word(word), ..] if word.starts_with(|c: char| c.is_ascii_digit()) => word.clone(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(sql: &str) -> Vec<(String, usize, bool)> {
        let schema = parse(sql).expect("columns");
        schema
            .columns
            .into_iter()
            .map(|column| (column.name, column.stored_at, column.rowid))
            .collect()
    }

    #[test]
    fn knows_where_each_column_is_stored() {
        assert_eq!(
            stored(
                "CREATE TABLE \"a(b\" (id INTEGER PRIMARY KEY, -- the key, really\n \
                 [two words] DECIMAL(10,2) DEFAULT 'x,)y', twice INT AS (id * 2), z TEXT, \
                 CHECK (z <> 'PRIMARY KEY'))"
            ),
            [
                ("id".into(), 0, true),
                ("two words".into(), 1, false),
                ("twice".into(), 0, false),
                ("z".into(), 2, false)
            ]
        );
        assert_eq!(
            stored("CREATE TABLE t(a, b INTEGER, c, PRIMARY KEY(c, a)) WITHOUT ROWID"),
            [
                ("a".into(), 1, false),
                ("b".into(), 2, false),
                ("c".into(), 0, false)
            ]
        );
        let schema =
            parse("CREATE TABLE t(p REAL DEFAULT -1.5, q FLOATING POINT)").expect("columns");
        assert!(schema.columns[0].real && !schema.columns[1].real);
        assert_eq!(schema.columns[0].default.as_deref(), Some("-1.5"));
    }
}
