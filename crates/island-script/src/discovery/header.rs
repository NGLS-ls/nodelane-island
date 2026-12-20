use super::{PluginCommand, PluginSpec, ReadError, config, schema};
use island_core::{activity::HOST_ALERT_CHANNEL, arbiter::PluginPolicy, prefs::PluginIcon};
use serde::de::{DeserializeOwned, IntoDeserializer};
use std::{collections::BTreeMap, ops::Range, path::Path, sync::Arc};
use toml_edit::{ImDocument, Item, TableLike};

pub(super) fn decode<T: DeserializeOwned>(item: Item) -> Result<T, toml_edit::de::Error> {
    let value = item.into_value().expect("a parsed TOML item has a value");
    T::deserialize(value.into_deserializer())
}

pub(super) fn parse(
    source: &Path,
    origin: Option<Arc<str>>,
    script: Arc<str>,
    directory_plugin: bool,
) -> Result<PluginSpec, ReadError> {
    let mut lines = first_block(&script)?;
    let first = lines.next_line;
    let opening = match lines.by_ref().find(|(_, line)| !line.trim().is_empty()) {
        Some((n, line)) if line.trim() == "==IslandPlugin==" => n,
        other => {
            return Err(ReadError::at(
                other.map_or(first, |(n, _)| n),
                "missing ==IslandPlugin== Header",
            ));
        }
    };
    let mut fields = BTreeMap::new();
    let end = loop {
        let (n, line) = lines
            .next()
            .ok_or_else(|| ReadError::at(opening, "missing ==/IslandPlugin=="))?;
        let line = line.trim();
        let line = line
            .match_indices("--")
            .find(|(i, _)| *i == 0 || line[..*i].ends_with(char::is_whitespace))
            .map_or(line, |(i, _)| line[..i].trim_end());
        if line == "==/IslandPlugin==" {
            break n;
        }
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if !key.starts_with('@')
            || key.len() == 1
            || fields.insert(key, (n, value.trim())).is_some()
        {
            return Err(ReadError::at(
                n,
                format!("invalid or duplicate Header field {key:?}"),
            ));
        }
    };
    let required = |key| match fields.get(key).copied() {
        Some((n, "")) => Err(ReadError::at(n, format!("empty {key}"))),
        None => Err(ReadError::at(end, format!("missing {key}"))),
        Some(field) => Ok(field),
    };
    let (id_line, id) = required("@id")?;
    if id == HOST_ALERT_CHANNEL
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ReadError::at(id_line, format!("invalid plugin id {id:?}")));
    }
    let (api_line, api) = required("@api")?;
    let api = api
        .parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| ReadError::at(api_line, "无效的 @api 主版本"))?;
    let name = required("@name")?.1.to_owned();
    let version = required("@version")?.1.to_owned();
    for key in ["@min_host", "@license", "@source", "@tags"] {
        if fields.contains_key(key) {
            let (line, value) = required(key)?;
            crate::package::validate_field(key, value)
                .map_err(|error| ReadError::at(line, error.to_string()))?;
        }
    }
    // 未绑定运行来源时只是读包，仍须能展示不兼容版本的详情。
    let minimum = fields.get("@min_host");
    if origin.is_some()
        && let Some(reason) = crate::package::incompatibility(api, minimum.map(|&(_, s)| s))
    {
        let line = if api == 1 {
            minimum.map_or(api_line, |&(line, _)| line)
        } else {
            api_line
        };
        return Err(ReadError::at(line, reason));
    }
    let optional = |key| {
        fields
            .get(key)
            .map(|&(_, s)| s)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let icon = fields
        .get("@icon")
        .map(|&(n, s)| {
            PluginIcon::parse(s).ok_or_else(|| {
                ReadError::at(
                    n,
                    "invalid @icon: expected a symbol, glyph or plugin-relative image path",
                )
            })
        })
        .transpose()?;
    let mut settings = None;
    let mut channels = None;
    let mut commands = None;
    while let Some((n, line)) = lines.next() {
        match line.trim() {
            "" => {}
            "==Settings==" if settings.is_none() => {
                settings = Some(lines.section(n, "==/Settings==")?)
            }
            "==Channels==" if channels.is_none() => {
                channels = Some(lines.section(n, "==/Channels==")?)
            }
            "==Commands==" if commands.is_none() => {
                commands = Some(lines.section(n, "==/Commands==")?)
            }
            other => {
                return Err(ReadError::at(
                    n,
                    format!("unexpected Header line {other:?}"),
                ));
            }
        }
    }
    let schema = settings
        .as_ref()
        .map(schema::parse)
        .transpose()?
        .unwrap_or_default();
    let settings = config::pure_table(&schema.defaults()).expect("Header defaults came from TOML");
    let (channels, channel_meta) = config::channels(channels.as_ref())?;
    let origin = origin.unwrap_or_default();
    let mut declarations = Vec::new();
    if let Some(section) = commands {
        for (key, item) in section.doc.iter() {
            let d = section.declaration(key, item)?;
            if declarations.len() == 64 {
                return Err(ReadError::at(d.line, "每个插件最多声明 64 个命令"));
            }
            if key.is_empty()
                || key.len() > 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(ReadError::at(
                    d.line,
                    "命令 ID 应为 1–64 个字母、数字、下划线或连字符",
                ));
            }
            let text = |field: &str, limit| -> Result<Arc<str>, ReadError> {
                let value: String = d.required(field)?;
                if value.trim().is_empty()
                    || value.chars().count() > limit
                    || value.contains(char::is_control)
                {
                    return Err(d.error(field, format!("请填写 1–{limit} 个字符的单行文本")));
                }
                Ok(value.into())
            };
            d.check_fields(&["kind", "label", "description"], &[])?;
            if d.optional::<String>("kind")?.is_some_and(|v| v != "action") {
                return Err(d.error("kind", "只支持 action，活动由宿主自动提供展开入口"));
            }
            declarations.push(PluginCommand {
                key: format!("{id}.{key}@{origin}").into(),
                id: key.into(),
                label: text("label", 80)?,
                description: d
                    .fields
                    .contains_key("description")
                    .then(|| text("description", 256))
                    .transpose()?,
            });
        }
    }
    Ok(PluginSpec {
        id: id.to_owned(),
        origin,
        commands: declarations.into(),
        id_line,
        policy: PluginPolicy {
            name: Some(name.as_str().into()),
            channels,
            channel_meta,
            ..PluginPolicy::default()
        },
        name,
        version,
        api,
        author: optional("@author"),
        description: optional("@description"),
        icon,
        icon_text: optional("@icon"),
        min_host: optional("@min_host"),
        license: optional("@license"),
        source_url: optional("@source"),
        tags: fields
            .get("@tags")
            .map(|(_, value)| value.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
        schema,
        settings_diagnostics: Vec::new(),
        source: source.into(),
        local_entry: None,
        directory_plugin,
        script,
        settings,
    })
}

/// Count lines in the original bytes (including shebang, comments and CRLF).
pub(super) fn line_at(text: &str, first: usize, offset: usize) -> usize {
    first
        + text.as_bytes()[..offset.min(text.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
}

pub(super) fn field_span(
    table: &dyn TableLike,
    key: &str,
    index: Option<usize>,
) -> Option<Range<usize>> {
    if let Some(index) = index
        && let Some(item) = table.get(key)
    {
        if let Some(span) = item
            .as_array()
            .and_then(|a| a.get(index))
            .and_then(|v| v.span())
        {
            return Some(span);
        }
        if let Some(span) = item
            .as_array_of_tables()
            .and_then(|a| a.get(index))
            .and_then(|t| t.span())
        {
            return Some(span);
        }
    }
    table.key(key).and_then(|k| k.span())
}

/// Only a BOM, shebang, whitespace or line comments may precede the first long comment.
fn first_block(source: &str) -> Result<Lines<'_>, ReadError> {
    let after_line = |s: &str| s.find(['\n', '\r']).unwrap_or(s.len());
    let line_of = |suffix: &str| line_at(source, 1, source.len() - suffix.len());
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    if rest.starts_with("#!") {
        rest = &rest[after_line(rest)..];
    }
    loop {
        rest = rest.trim_ascii_start();
        let comment = rest.strip_prefix("--").ok_or_else(|| {
            ReadError::at(
                line_of(rest),
                "expected a leading ==IslandPlugin== Header comment",
            )
        })?;
        if let Some(bracket) = comment.strip_prefix('[') {
            let tail = bracket.trim_start_matches('=');
            if let Some(body) = tail.strip_prefix('[') {
                let equals = &bracket[..bracket.len() - tail.len()];
                let close = format!("]{equals}]");
                let (text, _) = body
                    .split_once(&close)
                    .ok_or_else(|| ReadError::at(line_of(rest), "unterminated Header comment"))?;
                return Ok(Lines {
                    rest: text,
                    next_line: line_of(body),
                });
            }
        }
        rest = &comment[after_line(comment)..];
    }
}

struct Lines<'a> {
    rest: &'a str,
    next_line: usize,
}

impl<'a> Iterator for Lines<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let (line, rest) = self.rest.split_once('\n').unwrap_or((self.rest, ""));
        self.rest = rest;
        self.next_line += 1;
        Some((self.next_line - 1, line))
    }
}

impl<'a> Lines<'a> {
    fn section(&mut self, opening: usize, end: &str) -> Result<Section<'a>, ReadError> {
        let body = self.rest;
        let first = self.next_line;
        let mut error = None;
        while !self.rest.is_empty() {
            let offset = body.len() - self.rest.len();
            if self.next().is_some_and(|(_, line)| line.trim() == end) {
                // A literal end marker inside a multiline TOML string is part of the value.
                match ImDocument::parse(&body[..offset]) {
                    Ok(doc) => return Ok(Section { doc, first }),
                    Err(e) => {
                        error = Some(ReadError::at(
                            line_at(body, first, e.span().map_or(0, |s| s.start)),
                            e.message(),
                        ));
                    }
                }
            }
        }
        Err(error.unwrap_or_else(|| ReadError::at(opening, format!("missing {end}"))))
    }
}

pub(super) struct Section<'a> {
    pub doc: ImDocument<&'a str>,
    first: usize,
}

impl Section<'_> {
    pub fn declaration<'a>(
        &'a self,
        key: &'a str,
        item: &'a Item,
    ) -> Result<Declaration<'a>, ReadError> {
        let line = line_at(
            self.doc.raw(),
            self.first,
            self.doc
                .key(key)
                .and_then(|k| k.span())
                .map_or(0, |s| s.start),
        );
        let fields = item
            .as_table_like()
            .ok_or_else(|| ReadError::at(line, format!("{key:?}: expected a declaration table")))?;
        Ok(Declaration {
            key,
            fields,
            text: self.doc.raw(),
            first: self.first,
            line,
        })
    }
}

pub(super) struct Declaration<'a> {
    pub key: &'a str,
    fields: &'a dyn TableLike,
    text: &'a str,
    first: usize,
    pub line: usize,
}

impl Declaration<'_> {
    fn at_span(&self, span: Option<Range<usize>>) -> usize {
        span.map_or(self.line, |s| line_at(self.text, self.first, s.start))
    }

    pub fn error(&self, field: &str, reason: impl std::fmt::Display) -> ReadError {
        let line = self.at_span(field_span(self.fields, field, None));
        ReadError::at(line, format!("{:?}.{field}: {reason}", self.key))
    }

    pub fn validation_error(&self, e: &island_core::prefs::ValidationError) -> ReadError {
        ReadError::at(
            self.at_span(field_span(self.fields, e.field, e.index)),
            e.to_string(),
        )
    }

    pub fn check_fields(&self, common: &[&str], extra: &[&str]) -> Result<(), ReadError> {
        for (field, _) in self.fields.iter() {
            if !common.contains(&field) && !extra.contains(&field) {
                return Err(self.error(field, "unknown declaration field"));
            }
        }
        Ok(())
    }

    pub fn required<T: DeserializeOwned>(&self, field: &str) -> Result<T, ReadError> {
        self.optional(field)?
            .ok_or_else(|| self.error(field, "missing required field"))
    }

    pub fn optional<T: DeserializeOwned>(&self, field: &str) -> Result<Option<T>, ReadError> {
        self.fields
            .get(field)
            .map(|v| {
                decode(v.clone()).map_err(|e| {
                    ReadError::at(
                        self.at_span(e.span()),
                        format!("{:?}.{field}: {}", self.key, e.message()),
                    )
                })
            })
            .transpose()
    }
}
