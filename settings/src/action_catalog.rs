//! The action picker and argument forms share checked metadata. IPC's parser remains the
//! authority; editing never runs an action, and a binding preview is ordinary config TOML.
use serde::Deserialize;
use serde_json::{Map, Value};
use skarn_ipc::{
    bind::{BindFlags, BindValue},
    Action,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Argument {
    pub name: String,
    pub kind: String,
    pub optional: bool,
    pub sample: Value,
    pub choices: Vec<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub label: String,
    pub seed: Map<String, Value>,
    pub fields: Vec<Argument>,
}
pub fn catalogue() -> &'static [Spec] {
    static TABLE: OnceLock<Vec<Spec>> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../data/actions.json")).expect("action metadata")
    })
}
pub fn spec(name: &str) -> &'static Spec {
    catalogue()
        .iter()
        .find(|a| a.name == name)
        .expect("catalogue action")
}

/// Values are kept as text while typing, including incomplete numbers and TOML containers.
#[derive(Clone, Debug)]
pub struct Form {
    pub action: String,
    pub values: BTreeMap<String, String>,
    pub enabled: BTreeSet<String>,
    pub flags: BindFlags,
}
impl Form {
    pub fn new(name: &str) -> Self {
        let item = spec(name);
        Self::from_args(name, &item.seed, BindFlags::default())
    }
    fn from_args(name: &str, args: &Map<String, Value>, flags: BindFlags) -> Self {
        Self {
            action: name.into(),
            values: spec(name)
                .fields
                .iter()
                .map(|field| {
                    let value = args.get(&field.name).unwrap_or(&field.sample);
                    (
                        field.name.clone(),
                        if matches!(field.kind.as_str(), "string" | "enum" | "union")
                            && (value.is_string() || value.is_null())
                        {
                            value.as_str().unwrap_or("").into()
                        } else {
                            toml_value(value).map(|v| v.to_string()).unwrap_or_default()
                        },
                    )
                })
                .collect(),
            enabled: args.keys().cloned().collect(),
            flags,
        }
    }
    pub fn from_bind(bind: &BindValue) -> Self {
        match bind {
            BindValue::Bind { action, flags } => Self::from_args(
                action.name(),
                action.to_value()[action.name()].as_object().unwrap(),
                *flags,
            ),
            BindValue::Unbind => Self::new("spawn"),
        }
    }
    pub fn value(&self) -> Result<BindValue, String> {
        let mut args = Map::new();
        for field in &spec(&self.action).fields {
            if field.optional && !self.enabled.contains(&field.name) {
                continue;
            }
            let input = self
                .values
                .get(&field.name)
                .map(String::as_str)
                .unwrap_or("");
            let parsed = if self.action == "rename-workspace"
                && field.name == "name"
                && input.is_empty()
            {
                Value::Null
            } else {
                match field.kind.as_str() {
                    "string" | "enum" => Value::String(input.into()),
                    "union"
                        if ["workspace", "layout", "width", "height"]
                            .contains(&field.name.as_str())
                            && (input.starts_with('+') || input.starts_with('-')) =>
                    {
                        Value::String(input.into())
                    }
                    "union"
                        if self.action == "spawn"
                            && field.name == "command"
                            && !input.trim_start().starts_with('[') =>
                    {
                        Value::String(input.into())
                    }
                    "union" => parse_toml(input).unwrap_or_else(|_| Value::String(input.into())),
                    _ => parse_toml(input).map_err(|error| format!("{}: {error}", field.name))?,
                }
            };
            if let Some(n) = parsed.as_f64() {
                if !n.is_finite()
                    || field.min.is_some_and(|min| n < min)
                    || field.max.is_some_and(|max| n > max)
                {
                    return Err(format!(
                        "{} must be within {:?} .. {:?}",
                        field.name, field.min, field.max
                    ));
                }
            }
            args.insert(field.name.clone(), parsed);
        }
        let action = Action::from_value(Value::Object(Map::from_iter([(
            self.action.clone(),
            Value::Object(args),
        )])))?;
        let value = BindValue::Bind {
            action,
            flags: self.flags,
        };
        // Checks IPC-only actions and incompatible flags with the same parser as the config.
        BindValue::from_value(value.to_value())
    }
}

pub fn parse_toml(text: &str) -> Result<Value, String> {
    let mut wrapper: BTreeMap<String, Value> =
        toml_edit::de::from_str(&format!("v = {text}")).map_err(|e| e.to_string())?;
    wrapper.remove("v").ok_or_else(|| "Enter a value".into())
}
pub fn toml_value(value: &Value) -> Result<toml_edit::Value, String> {
    Ok(match value {
        Value::String(text) => text.clone().into(),
        Value::Bool(on) => (*on).into(),
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                n.into()
            } else {
                number.as_f64().ok_or("number is too large")?.into()
            }
        }
        Value::Array(values) => {
            let mut array = toml_edit::Array::new();
            for value in values {
                array.push(toml_value(value)?);
            }
            array.into()
        }
        Value::Object(values) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, value) in values {
                table.insert(key, toml_value(value)?);
            }
            table.fmt();
            table.into()
        }
        // The sole required nullable action argument is rename-workspace.name. Its empty
        // string spelling means the same as null, and is representable in TOML.
        Value::Null => "".into(),
    })
}

pub fn bind_toml(bind: &BindValue) -> Result<toml_edit::Value, String> {
    if let BindValue::Bind { action, flags } = bind {
        let canonical = action.to_value();
        let args = canonical[action.name()].as_object().unwrap();
        if *flags == BindFlags::default() && args.is_empty() {
            return Ok(action.name().into());
        }
        // Prefer the familiar scalar form when the action parser agrees it means exactly this.
        if args.len() == 1 {
            let candidate = Value::Object(Map::from_iter([(
                action.name().into(),
                args.values().next().unwrap().clone(),
            )]));
            if Action::from_value(candidate.clone()).as_ref() == Ok(action) {
                let mut candidate = candidate.as_object().unwrap().clone();
                for (key, value) in bind.to_value().as_object().unwrap() {
                    if key != action.name() {
                        candidate.insert(key.clone(), value.clone());
                    }
                }
                return toml_value(&Value::Object(candidate));
            }
        }
    }
    toml_value(&bind.to_value())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Probe serde's actual struct variant field lists, including skipped optional arguments.
    // This deliberately bypasses Action's permissive syntax normalizer, using its canonical
    // remote derive. Adding an argument without a form must fail even if no golden uses it yet.
    struct Fields(&'static str);
    impl<'de> serde::de::Deserializer<'de> for Fields {
        type Error = serde::de::value::Error;
        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("expected action struct"))
        }
        fn deserialize_enum<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            _: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_enum(self)
        }
        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom(fields.join("\n")))
        }
        serde::forward_to_deserialize_any! { bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map identifier ignored_any }
    }
    impl<'de> serde::de::EnumAccess<'de> for Fields {
        type Error = serde::de::value::Error;
        type Variant = Self;
        fn variant_seed<V: serde::de::DeserializeSeed<'de>>(
            self,
            seed: V,
        ) -> Result<(V::Value, Self), Self::Error> {
            use serde::de::IntoDeserializer;
            seed.deserialize(self.0.into_deserializer())
                .map(|value| (value, self))
        }
    }
    impl<'de> serde::de::VariantAccess<'de> for Fields {
        type Error = serde::de::value::Error;
        fn unit_variant(self) -> Result<(), Self::Error> {
            Err(serde::de::Error::custom(""))
        }
        fn newtype_variant_seed<T: serde::de::DeserializeSeed<'de>>(
            self,
            seed: T,
        ) -> Result<T::Value, Self::Error> {
            seed.deserialize(self)
        }
        fn tuple_variant<V: serde::de::Visitor<'de>>(
            self,
            _: usize,
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("unexpected tuple action"))
        }
        fn struct_variant<V: serde::de::Visitor<'de>>(
            self,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom(fields.join("\n")))
        }
    }
    #[test]
    fn every_actual_action_argument_has_a_form_field() {
        for name in Action::NAMES {
            let error = Action::deserialize(Fields(name)).unwrap_err();
            let actual: BTreeSet<_> = error.to_string().lines().map(str::to_owned).collect();
            let described: BTreeSet<_> = spec(name).fields.iter().map(|f| f.name.clone()).collect();
            assert_eq!(actual, described, "{name}: argument form drift");
        }
    }

    #[test]
    fn catalogue_covers_every_action_and_every_documented_argument() {
        let names: BTreeSet<_> = catalogue().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, Action::NAMES.iter().copied().collect());
        for item in catalogue() {
            let raw = Value::Object(Map::from_iter([(
                item.name.clone(),
                Value::Object(item.seed.clone()),
            )]));
            let action = Action::from_value(raw).unwrap_or_else(|e| panic!("{}: {e}", item.name));
            if action.bindable() {
                let form = Form::new(&item.name);
                let bind = form
                    .value()
                    .unwrap_or_else(|e| panic!("{}: {e}", item.name));
                let written = bind_toml(&bind).unwrap();
                assert_eq!(
                    BindValue::from_value(parse_toml(&written.to_string()).unwrap()).unwrap(),
                    bind
                );
            }
        }
        for line in include_str!("../../ipc/tests/golden/actions.jsonl").lines() {
            let example: Value = serde_json::from_str(line).unwrap();
            let (name, args) = example.as_object().unwrap().iter().next().unwrap();
            let item = spec(name);
            for key in args.as_object().unwrap().keys() {
                assert!(item.fields.iter().any(|f| &f.name == key), "{name}.{key}");
            }
            let action = Action::from_value(example).unwrap();
            if action.bindable() {
                let bind = BindValue::action(action);
                assert_eq!(Form::from_bind(&bind).value().unwrap(), bind);
            }
        }
    }
}
