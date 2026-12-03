//! Reader for the SDK's bounded subset of C. Other ABIs in the same headers
//! are deliberately opaque; nothing in the managed/frame-pump API is callable.
use std::{collections::BTreeMap, fs, io, path::Path};

pub(super) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Debug, PartialEq)]
pub(super) struct Field {
    pub ty: String,
    pub name: String,
}

#[derive(Default)]
pub(super) struct Header {
    pub calls: BTreeMap<String, Vec<Field>>,
    pub records: BTreeMap<String, Vec<Field>>,
    pub callbacks: BTreeMap<String, (String, Vec<String>)>,
    defines: BTreeMap<String, String>,
}

fn insert<T>(map: &mut BTreeMap<String, T>, name: &str, value: T) -> io::Result<()> {
    if map.insert(name.into(), value).is_some() {
        return Err(invalid(format!("duplicate declaration: {name}")));
    }
    Ok(())
}

fn field(words: &[&str]) -> io::Result<Field> {
    match words.split_last() {
        Some((name, ty)) if !ty.is_empty() => Ok(Field {
            ty: ty.join(" "),
            name: (*name).into(),
        }),
        _ => Err(invalid(format!("expected a named field: {words:?}"))),
    }
}

const RECORDS: &[&str] = &[
    "syntra_view_t",
    "syntra_bytes_t",
    "syntra_managed_config_t",
    "syntra_listener_config_t",
    "syntra_tcp_endpoint_t",
    "syntra_tcp_route_t",
    "syntra_tcp_route_policy_t",
    "syntra_gateway_config_t",
    "syntra_provider_gateway_config_t",
    "syntra_provider_gateway_budget_config_t",
    "syntra_provider_gateway_options_t",
    "syntra_tcp_attempt_limits_t",
    "syntra_tcp_fractional_attempt_limits_t",
    "syntra_provider_peer_t",
    "syntra_provider_info_t",
    "syntra_managed_result_t",
    "syntra_lane_status_t",
    "syntra_sdk_recovery_config_t",
    "syntra_sdk_recovery_request_t",
    "syntra_sdk_recovery_output_t",
    "syntra_sdk_recovery_status_t",
    "syntra_sdk_host_recovery_request_t",
    "syntra_sdk_host_recovery_result_t",
    "syntra_manifest_t",
    "syntra_progress_t",
];

impl Header {
    pub fn load(root: &Path) -> io::Result<Self> {
        let mut h = Self::default();
        for part in ["production", "recovery", "managed", "go"] {
            let path = root.join(format!("rust/bridge/ffi/include/syntra_{part}.h"));
            h.parse(
                &fs::read_to_string(&path)?,
                &format!("SYNTRA_{}_H", part.to_uppercase()),
            )
            .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        }
        Ok(h)
    }

    pub fn number(&self, name: &str) -> io::Result<i32> {
        let raw = self
            .defines
            .get(name)
            .ok_or_else(|| invalid(format!("missing {name}")))?;
        let raw = raw
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(raw);
        raw.strip_suffix('u')
            .unwrap_or(raw)
            .parse()
            .map_err(|_| invalid(format!("unsupported {name}: {raw}")))
    }

    pub fn record(&self, name: &str) -> io::Result<&[Field]> {
        self.records
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| invalid(format!("missing {name}")))
    }

    fn parse(&mut self, src: &str, guard: &str) -> io::Result<()> {
        // Remove comments before recognizing any directives or declarations.
        let mut text = String::new();
        let mut rest = src;
        while let Some((before, comment)) = rest.split_once("/*") {
            text.push_str(before);
            text.push(' ');
            rest = comment
                .split_once("*/")
                .ok_or_else(|| invalid("unclosed C comment"))?
                .1;
        }
        text.push_str(rest);
        let mut body = String::new();
        let lines: Vec<_> = text
            .lines()
            .map(|l| l.split("//").next().unwrap_or_default().trim())
            .filter(|l| !l.is_empty())
            .collect();
        let [open, define, lines @ .., "#endif"] = lines.as_slice() else {
            return Err(invalid("expected guarded header"));
        };
        if *open != format!("#ifndef {guard}") || *define != format!("#define {guard}") {
            return Err(invalid("unexpected include guard"));
        }
        let mut lines = lines.iter().copied();
        while let Some(line) = lines.next() {
            if let Some(directive) = line.strip_prefix('#') {
                match directive.split_whitespace().collect::<Vec<_>>().as_slice() {
                    ["define", name, value @ ..]
                        if name.starts_with("SYNTRA_") && !value.is_empty() =>
                    {
                        if name.starts_with("SYNTRA_SDK_")
                            && !matches!(
                                *name,
                                "SYNTRA_SDK_CANCELLED"
                                    | "SYNTRA_SDK_DEADLINE"
                                    | "SYNTRA_SDK_NOT_READY"
                                    | "SYNTRA_SDK_NOTIFICATION_PAYLOAD"
                                    | "SYNTRA_SDK_NOTIFICATION_LOSS"
                                    | "SYNTRA_SDK_NOTIFICATION_CLOSED"
                            )
                        {
                            return Err(invalid(format!("unknown SDK constant: {name}")));
                        }
                        insert(&mut self.defines, name, value.join(" "))?;
                    }
                    ["ifdef", "__cplusplus"]
                        if matches!(lines.next(), Some("extern \"C\" {" | "}"))
                            && lines.next() == Some("#endif") =>
                    {
                        ()
                    }
                    ["ifndef", "SYNTRA_OWNER_DEFINED"]
                        if lines.next() == Some("#define SYNTRA_OWNER_DEFINED")
                            && lines.next() == Some("typedef struct syntra_t syntra_t;")
                            && lines.next() == Some("#endif") =>
                    {
                        ()
                    }
                    ["include", "<stdint.h>"
                    | "<stddef.h>"
                    | "\"syntra_managed.h\""
                    | "\"syntra_recovery.h\""
                    | "\"syntra_production.h\""] => (),
                    _ if matches!(
                        directive,
                        "ifdef SYNTRA_FIXTURE_H"
                            | "if defined(__wasm__) || defined(__wasm32__) || defined(__wasm64__)"
                    ) && lines.next().is_some_and(|l| l.starts_with("#error "))
                        && lines.next() == Some("#endif") =>
                    {
                        ()
                    }
                    _ => {
                        return Err(invalid(format!(
                            "unsupported preprocessor directive: #{directive}"
                        )))
                    }
                }
            } else {
                body.push_str(line);
                body.push(' ');
            }
        }
        for c in ['*', ',', '(', ')', '{', '}', ';'] {
            body = body.replace(c, &format!(" {c} "));
        }
        let mut decl = Vec::new();
        let mut record = false;
        for token in body.split_whitespace() {
            match token {
                "{" if !record => record = true,
                "}" if record => record = false,
                "{" | "}" => return Err(invalid("unexpected C brace")),
                ";" if !record => {
                    self.declaration(&decl)?;
                    decl.clear();
                    continue;
                }
                _ => (),
            }
            decl.push(token);
        }
        if !decl.is_empty() {
            return Err(invalid("unterminated C declaration"));
        }
        Ok(())
    }

    fn declaration(&mut self, d: &[&str]) -> io::Result<()> {
        match d {
            ["typedef", "struct", name, "{", body @ .., ";", "}", alias]
                if RECORDS.contains(name) && name == alias =>
            {
                let mut fields = Vec::new();
                for group in body.split(|s| *s == ";") {
                    let mut parts = group.split(|s| *s == ",");
                    let first = field(parts.next().unwrap_or_default())?;
                    let ty = first.ty.clone();
                    fields.push(first);
                    for p in parts {
                        let [n] = p else {
                            return Err(invalid(format!("bad {name} field: {p:?}")));
                        };
                        if ty.contains('*') {
                            return Err(invalid("grouped pointer declarators not supported"));
                        }
                        fields.push(Field {
                            name: (*n).into(),
                            ty: ty.clone(),
                        });
                    }
                }
                insert(&mut self.records, name, fields)
            }
            ["int32_t", name, "(", params @ .., ")"] if name.starts_with("syntra_sdk_") => insert(
                &mut self.calls,
                name,
                params
                    .split(|s| *s == ",")
                    .map(field)
                    .collect::<io::Result<_>>()?,
            ),
            ["typedef", ret, "(", "*", name, ")", "(", args @ .., ")"]
                if name.starts_with("syntra_sdk_") =>
            {
                insert(
                    &mut self.callbacks,
                    name,
                    (
                        (*ret).into(),
                        args.split(|s| *s == ",").map(|p| p.join(" ")).collect(),
                    ),
                )
            }
            ["void", "syntra_free", "(", "uint8_t", "*", ",", "uintptr_t", "len", ")"] => {
                insert(&mut self.calls, "syntra_free", Vec::new())
            }
            _ if d
                .iter()
                .any(|s| s.starts_with("syntra_sdk_") || *s == "syntra_free") =>
            {
                Err(invalid(format!(
                    "unsupported SDK declaration: {}",
                    d.join(" ")
                )))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_unconditional_sdk_prototypes() {
        for bad in [
            "#ifdef __cplusplus\nint32_t syntra_sdk_hidden(uint64_t id);\n#endif",
            "#define syntra_sdk_open redirected",
            "void syntra_sdk_status(uint64_t id);",
        ] {
            let header = format!("#ifndef H\n#define H\n{bad}\n#endif\n");
            assert!(Header::default().parse(&header, "H").is_err(), "{bad}");
        }
    }
}
