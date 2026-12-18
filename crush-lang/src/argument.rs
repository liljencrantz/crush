use crate::lang::ast::source::Source;
/**
Code for managing arguments passed in to commands
 */
use crate::lang::errors::{CrushError, CrushResult, argument_error, command_error, error};
use crate::lang::serialization::model;
use crate::lang::state::contexts::EvalContext;
use crate::lang::value::Value;
use crate::lang::value::ValueDefinition;
use crate::lang::value::ValueType;
use crate::util::repr::{Repr, ReprExt};
use std::collections::HashSet;
use std::fmt::{Display, Formatter};

#[derive(Debug, Clone)]
pub enum ArgumentType {
    Named(Source),
    Unnamed,
    ArgumentList,
    ArgumentDict,
}

#[derive(Debug, Clone, Copy)]
pub enum SwitchStyle {
    None,
    Single,
    Double,
}

impl TryFrom<i32> for SwitchStyle {
    type Error = CrushError;

    fn try_from(s: i32) -> Result<Self, Self::Error> {
        match s {
            x if x == model::SwitchStyle::None as i32 => Ok(SwitchStyle::None),
            x if x == model::SwitchStyle::Single as i32 => Ok(SwitchStyle::Double),
            x if x == model::SwitchStyle::Double as i32 => Ok(SwitchStyle::Double),
            _ => error("Invalid switch style"),
        }
    }
}

impl Into<i32> for SwitchStyle {
    fn into(self) -> i32 {
        match self {
            SwitchStyle::None => model::SwitchStyle::None.into(),
            SwitchStyle::Single => model::SwitchStyle::Single.into(),
            SwitchStyle::Double => model::SwitchStyle::Double.into(),
        }
    }
}

impl ArgumentType {
    pub fn is_some(&self) -> bool {
        matches!(self, ArgumentType::Named(_))
    }

    pub fn is_this(&self) -> bool {
        if let ArgumentType::Named(v) = self {
            v.text() == "this"
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct BaseArgument<A: Clone, C: Clone> {
    pub argument_type: A,
    pub switch_style: SwitchStyle,
    pub value: C,
    pub source: Source,
}

impl<A: Clone, C: Clone> BaseArgument<A, C> {
    pub fn error<T>(&self, message: impl Into<String>) -> CrushResult<T> {
        argument_error(message, &self.source)
    }
}

pub type ArgumentDefinition = BaseArgument<ArgumentType, ValueDefinition>;

impl ArgumentDefinition {
    pub fn named(name: &Source, value: ValueDefinition) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::Named(name.clone()),
            switch_style: SwitchStyle::None,
            source: value.source().clone(),
            value,
        }
    }

    pub fn named_with_style(
        name: &Source,
        switch_style: SwitchStyle,
        value: ValueDefinition,
    ) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::Named(name.clone()),
            switch_style,
            source: value.source().clone(),
            value,
        }
    }

    pub fn unnamed(value: ValueDefinition) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::Unnamed,
            switch_style: SwitchStyle::None,
            source: value.source().clone(),
            value,
        }
    }

    pub fn list(value: ValueDefinition) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::ArgumentList,
            switch_style: SwitchStyle::None,
            source: value.source().clone(),
            value,
        }
    }

    pub fn dict(value: ValueDefinition) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::ArgumentDict,
            switch_style: SwitchStyle::None,
            source: value.source().clone(),
            value,
        }
    }

    pub fn unnamed_value(&self) -> CrushResult<ValueDefinition> {
        if self.argument_type.is_some() {
            error("Expected an unnamed argument")
        } else {
            Ok(self.value.clone())
        }
    }
}

/// How much is known about one argument's value when a command's `dynamic_output`
/// function (see `DynamicOutputFn` in `crate::lang::command`) runs: a literal or an
/// already-bound variable gives the real `Value`; something that would require running
/// another command to find out (e.g. `$(cmd pwd)`) only gives that command's own
/// statically-known `ValueType`; anything else is `Unknown`.
#[derive(Clone)]
pub enum ArgumentValue {
    Unknown,
    Type(ValueType),
    Value(Value),
}

/// One argument as seen by a command's `dynamic_output` function: the same shape as
/// `Argument`, but carrying an `ArgumentValue` instead of a real `Value`, since not every
/// argument's actual value is available without running something.
pub type ValidationArgument = BaseArgument<Option<String>, ArgumentValue>;

pub type Argument = BaseArgument<Option<String>, Value>;

/// How many positional arguments `UnnamedArgs` holds before it spills to the heap.
const UNNAMED_INLINE: usize = 4;

/// The positional arguments a `#[signature(...)]`-generated `parse` collects before
/// handing them out to its fields, in order. It used to be a `VecDeque`, which made
/// collecting even a single positional argument a heap allocation on nearly every
/// builtin call; this keeps the common case of a few arguments inline.
///
/// Only what the generated code needs: `push_back` while collecting, then
/// `pop_front`/`is_empty`/indexing while distributing. The first `pop_front` reverses
/// the items once, so popping from the front stays O(1) even for a command given
/// thousands of positional arguments.
pub struct UnnamedArgs {
    items: smallvec::SmallVec<[(Value, Source); UNNAMED_INLINE]>,
    reversed: bool,
}

impl UnnamedArgs {
    pub fn new() -> UnnamedArgs {
        UnnamedArgs { items: smallvec::SmallVec::new(), reversed: false }
    }

    pub fn push_back(&mut self, item: (Value, Source)) {
        if self.reversed {
            self.items.reverse();
            self.reversed = false;
        }
        self.items.push(item);
    }

    pub fn pop_front(&mut self) -> Option<(Value, Source)> {
        if !self.reversed {
            self.items.reverse();
            self.reversed = true;
        }
        self.items.pop()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }
}

impl std::ops::Index<usize> for UnnamedArgs {
    type Output = (Value, Source);

    fn index(&self, index: usize) -> &(Value, Source) {
        if self.reversed {
            &self.items[self.items.len() - 1 - index]
        } else {
            &self.items[index]
        }
    }
}

impl Argument {
    pub fn new(name: Option<String>, value: Value, source: &Source) -> Argument {
        Argument {
            argument_type: name,
            switch_style: SwitchStyle::None,
            value,
            source: source.clone(),
        }
    }

    pub fn unnamed(value: Value, source: &Source) -> Argument {
        Argument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value,
            source: source.clone(),
        }
    }

    pub fn named(name: &str, value: Value, source: &Source) -> Argument {
        Argument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value,
            source: source.clone(),
        }
    }

    pub fn named_with_style(
        name: &str,
        switch_style: SwitchStyle,
        value: Value,
        source: &Source,
    ) -> Argument {
        Argument {
            argument_type: Some(name.to_string()),
            switch_style,
            value,
            source: source.clone(),
        }
    }
}

pub trait ArgumentEvaluator {
    fn eval(&self, context: &mut EvalContext) -> CrushResult<(Vec<Argument>, Option<Value>)>;
}

impl ArgumentEvaluator for [ArgumentDefinition] {
    fn eval(&self, context: &mut EvalContext) -> CrushResult<(Vec<Argument>, Option<Value>)> {
        let mut this = None;
        let mut res = Vec::new();
        for a in self {
            if a.argument_type.is_this() {
                this = Some(a.value.eval_and_bind(context)?);
            } else {
                match &a.argument_type {
                    ArgumentType::Named(name) => res.push(Argument::named_with_style(
                        &name.text(),
                        a.switch_style,
                        a.value.eval_and_bind(context)?,
                        &a.source,
                    )),

                    ArgumentType::Unnamed => res.push(Argument::unnamed(
                        a.value.eval_and_bind(context)?,
                        &a.source,
                    )),

                    ArgumentType::ArgumentList => match a.value.eval_and_bind(context)? {
                        Value::List(l) => {
                            let mut copy: Vec<_> = l.iter().collect();
                            for v in copy.drain(..) {
                                res.push(Argument::unnamed(v, &a.source));
                            }
                        }
                        v => {
                            return argument_error(
                                format!(
                                    "Argument list must be of type list, was of type {}",
                                    v.value_type().brief()
                                ),
                                &a.source,
                            );
                        }
                    },

                    ArgumentType::ArgumentDict => match a.value.eval_and_bind(context)? {
                        Value::Dict(d) => {
                            let mut copy = d.elements();
                            for (key, value) in copy.drain(..) {
                                if let Value::String(name) = key {
                                    res.push(Argument::named(&name, value, &a.source));
                                } else {
                                    return command_error("Argument dict must have string keys");
                                }
                            }
                        }
                        v => {
                            return argument_error(
                                format!(
                                    "Argument dict must be of type dict, was of type {}",
                                    v.value_type().brief()
                                ),
                                &a.source,
                            );
                        }
                    },
                }
            }
        }
        Ok((res, this))
    }
}

impl ArgumentDefinition {
    /// This argument as written, with its value rendered by `value`.
    fn render(&self, value: impl Fn(&ValueDefinition) -> CrushResult<String>) -> CrushResult<String> {
        // An early-bound reference (see `ValueDefinition::Bound`) is shown as the
        // reference it was written as -- so a baked `--flag`'s `true` still renders as
        // `--flag`.
        let written = match &self.value {
            ValueDefinition::Bound { reference, .. } => reference.as_ref(),
            v => v,
        };
        Ok(match (&self.argument_type, written) {
            (ArgumentType::Named(name), ValueDefinition::Identifier(ts, _))
                if ts.text().eq("true") =>
            {
                format!("--{}", name.text())
            }
            (ArgumentType::Named(name), _) => format!("{}={}", name.text(), value(&self.value)?),
            (ArgumentType::Unnamed, _) => value(&self.value)?,
            (ArgumentType::ArgumentList, _) => format!("@ {}", value(&self.value)?),
            (ArgumentType::ArgumentDict, _) => format!("@@ {}", value(&self.value)?),
        })
    }
}

impl Repr for ArgumentDefinition {
    fn repr(&self) -> CrushResult<String> {
        self.render(|v| v.repr())
    }
}

impl Display for ArgumentDefinition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = self
            .render(|v| Ok(v.repr_or_display()))
            .map_err(|_| std::fmt::Error)?;
        f.write_str(&text)
    }
}

pub fn column_names(arguments: &Vec<Argument>) -> Vec<String> {
    let mut taken = HashSet::new();
    taken.insert("_".to_string());
    let mut res = Vec::new();
    let mut tmp = String::new();
    for arg in arguments {
        let mut name = match &arg.argument_type {
            None => "_",
            Some(name) => name,
        };
        if taken.contains(name) {
            let mut idx = 1;
            tmp.truncate(0);
            tmp.push_str(name);
            loop {
                tmp.push_str(idx.to_string().as_str());
                idx += 1;
                if !taken.contains(tmp.as_str()) {
                    name = tmp.as_str();
                    break;
                }
                tmp.truncate(name.len());
            }
        }
        taken.insert(name.to_string());
        res.push(name.to_string());
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::source::SourceType;
    use crate::lang::data::list::List;
    use crate::lang::ordered_string_map::OrderedStringMap;
    use crate::lang::state::contexts::CommandContext;
    use crate::lang::value::ValueType;
    use signature::signature;
    use std::sync::Arc;

    fn x(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(x)]
    struct AllowedValuesStringSignature {
        #[values("aa", "bb", "cc")]
        str_val: String,
    }

    #[signature(x)]
    struct AllowedValuesCharSignature {
        #[values('a', 'b', 'c')]
        char_val: char,
    }

    fn dynamic_output_probe(
        _receiver: Option<ArgumentValue>,
        input: crate::lang::command::PipeInputType,
        arguments: &[ValidationArgument],
    ) -> CrushResult<crate::lang::command::OutputType> {
        for arg in arguments {
            if arg.argument_type.as_deref() == Some("foo") {
                if let ArgumentValue::Value(Value::String(s)) = &arg.value {
                    return Ok(crate::lang::command::OutputType::Known(
                        if s.as_str() == "table" {
                            ValueType::Table(vec![].into())
                        } else {
                            ValueType::String
                        },
                    ));
                }
            }
        }
        match input {
            crate::lang::command::PipeInputType::Known(t) => {
                Ok(crate::lang::command::OutputType::Known(t))
            }
            _ => Ok(crate::lang::command::OutputType::Unknown),
        }
    }

    #[signature(x, dynamic_output = dynamic_output_probe)]
    // `foo` only exists for `#[signature(...)]`'s own argument-binding to exercise;
    // this test never reads it back afterward.
    #[allow(dead_code)]
    struct DynamicOutputSignature {
        #[unnamed()]
        foo: String,
    }

    #[test]
    fn dynamic_output_is_stored_and_callable() {
        let command = DynamicOutputSignature::create_command();
        let f = command
            .dynamic_output()
            .expect("expected a dynamic_output fn to be stored");

        let args = vec![ValidationArgument {
            argument_type: Some("foo".to_string()),
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Value(crate::value_literal!("table")),
            source: Source::new(SourceType::Input, Arc::from("")),
        }];
        match f(None, crate::lang::command::PipeInputType::None, &args).unwrap() {
            crate::lang::command::OutputType::Known(ValueType::Table(_)) => {}
            other => panic!("expected Known(Table), got {:?}", other),
        }

        let no_args: Vec<ValidationArgument> = vec![];
        match f(
            None,
            crate::lang::command::PipeInputType::Known(ValueType::Integer),
            &no_args,
        )
        .unwrap()
        {
            crate::lang::command::OutputType::Known(ValueType::Integer) => {}
            other => panic!("expected Known(Integer), got {:?}", other),
        }
    }

    #[test]
    fn commands_without_dynamic_output_have_none() {
        let command = AllowedValuesStringSignature::create_command();
        assert!(command.dynamic_output().is_none());
    }

    #[signature(x)]
    struct AllowedValuesIntSignature {
        #[values(1, 2, 3)]
        int_val: i128,
    }

    #[test]
    fn allowed_values() {
        let (printer, _) = crate::lang::printer::init(None);
        let a = AllowedValuesStringSignature::parse(
            vec![Argument::named(
                "str_val",
                crate::value_literal!("aa"),
                &Source::new(SourceType::Input, Arc::from("")),
            )],
            &printer,
        )
        .unwrap();
        assert_eq!(a.str_val, "aa");
        assert!(
            AllowedValuesStringSignature::parse(
                vec![Argument::named(
                    "str_val",
                    crate::value_literal!("zz"),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer,
            )
            .is_err()
        );

        let a = AllowedValuesCharSignature::parse(
            vec![Argument::named(
                "char_val",
                crate::value_literal!("a"),
                &Source::new(SourceType::Input, Arc::from("")),
            )],
            &printer,
        )
        .unwrap();
        assert_eq!(a.char_val, 'a');
        assert!(
            AllowedValuesCharSignature::parse(
                vec![Argument::named(
                    "char_val",
                    crate::value_literal!("z"),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer,
            )
            .is_err()
        );

        let a = AllowedValuesIntSignature::parse(
            vec![Argument::named(
                "int_val",
                Value::Integer(1),
                &Source::new(SourceType::Input, Arc::from("")),
            )],
            &printer,
        )
        .unwrap();
        assert_eq!(a.int_val, 1);

        assert!(
            AllowedValuesIntSignature::parse(
                vec![Argument::named(
                    "int_val",
                    Value::Integer(9),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer,
            )
            .is_err()
        );
    }

    #[signature(x)]
    struct OptionSignature {
        int_val: Option<i128>,
    }

    #[test]
    fn option_signature() {
        let (printer, _) = crate::lang::printer::init(None);
        assert_eq!(
            OptionSignature::parse(
                vec![Argument::named(
                    "int_val",
                    Value::Integer(9),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer,
            )
            .unwrap()
            .int_val,
            Some(9)
        );

        assert_eq!(
            OptionSignature::parse(vec![], &printer).unwrap().int_val,
            None
        );
    }

    #[signature(x)]
    struct DefaultSignature {
        #[default(8)]
        int_val: i128,
    }

    #[test]
    fn default_signature() {
        let (printer, _) = crate::lang::printer::init(None);
        assert_eq!(
            DefaultSignature::parse(
                vec![Argument::named(
                    "int_val",
                    Value::Integer(9),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer,
            )
            .unwrap()
            .int_val,
            9
        );

        assert_eq!(
            DefaultSignature::parse(vec![], &printer).unwrap().int_val,
            8
        );
    }

    #[signature(x)]
    struct ListSignature {
        list_val: Vec<String>,
    }

    #[test]
    fn list_signature() {
        let (printer, _) = crate::lang::printer::init(None);
        assert_eq!(
            ListSignature::parse(
                vec![
                    Argument::named(
                        "list_val",
                        crate::value_literal!("a"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "list_val",
                        crate::value_literal!("b"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "list_val",
                        crate::value_literal!("c"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                ],
                &printer,
            )
            .unwrap()
            .list_val,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );

        assert_eq!(
            ListSignature::parse(vec![], &printer).unwrap().list_val,
            Vec::<String>::new()
        );

        assert_eq!(
            ListSignature::parse(
                vec![
                    Argument::named(
                        "list_val",
                        crate::value_literal!("a"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "list_val",
                        List::new(ValueType::String, [crate::value_literal!("b"), crate::value_literal!("c")],).into(),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "list_val",
                        crate::value_literal!("d"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                ],
                &printer,
            )
            .unwrap()
            .list_val,
            vec![
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
                "d".to_string(),
            ]
        );
    }

    #[signature(x)]
    struct NamedSignature {
        #[named]
        unnamed_val: OrderedStringMap<String>,
    }

    #[test]
    fn named_signature() {
        let (printer, _) = crate::lang::printer::init(None);
        assert_eq!(
            NamedSignature::parse(
                vec![
                    Argument::named(
                        "a",
                        crate::value_literal!("A"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "b",
                        crate::value_literal!("B"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                    Argument::named(
                        "c",
                        crate::value_literal!("C"),
                        &Source::new(SourceType::Input, Arc::from("")),
                    ),
                ],
                &printer,
            )
            .unwrap()
            .unnamed_val
            .into_iter()
            .collect::<Vec<_>>(),
            vec![
                ("a".to_string(), "A".to_string()),
                ("b".to_string(), "B".to_string()),
                ("c".to_string(), "C".to_string()),
            ]
        );
    }

    #[signature(x)]
    struct NamedSignature2 {
        foo: Option<i128>,
        #[named]
        unnamed_val: OrderedStringMap<String>,
    }

    #[test]
    fn named_signature_type_check() {
        let (printer, _) = crate::lang::printer::init(None);
        let s: NamedSignature2 = NamedSignature2::parse(
            vec![Argument::named(
                "foo",
                crate::value_literal!("s"),
                &Source::new(SourceType::Input, Arc::from("")),
            )],
            &printer,
        )
        .unwrap();
        assert_eq!(s.foo, None);
        assert_eq!(
            s.unnamed_val.into_iter().collect::<Vec<_>>(),
            vec![("foo".to_string(), "s".to_string())]
        );
    }

    #[test]
    fn named_signature_with_bad_type() {
        let (printer, _) = crate::lang::printer::init(None);
        assert!(
            NamedSignature2::parse(
                vec![Argument::named(
                    "foo",
                    Value::Bool(true),
                    &Source::new(SourceType::Input, Arc::from("")),
                )],
                &printer
            )
            .is_err()
        );
    }
}
