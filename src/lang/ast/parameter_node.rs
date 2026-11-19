use super::tracked_string::TrackedString;
use super::{Node, NodeContext};
use crate::CrushResult;
use crate::lang::command::ParameterDefinition;
use crate::lang::value::{ValueDefinition, ValueType};

#[derive(Clone, Debug)]
pub enum ParameterNode {
    Parameter {
        name: TrackedString,
        parameter_type: Option<Box<Node>>,
        default: Option<Node>,
        documentation: Option<TrackedString>,
    },
    Named(TrackedString, Option<Box<Node>>, Option<TrackedString>),
    Unnamed(TrackedString, Option<Box<Node>>, Option<TrackedString>),
    Meta(TrackedString, TrackedString),
}

impl ParameterNode {
    pub fn parameter(
        is: impl Into<TrackedString>,
        parameter_type: Option<Box<Node>>,
        default: Option<Node>,
        doc: Option<impl Into<TrackedString>>,
    ) -> ParameterNode {
        let name = is.into().slice_to_end(1);
        ParameterNode::Parameter {
            name,
            parameter_type,
            default,
            documentation: doc.map(|t| t.into()),
        }
    }

    pub fn meta(key: impl Into<TrackedString>, value: impl Into<TrackedString>) -> ParameterNode {
        ParameterNode::Meta(key.into(), value.into())
    }

    pub fn unnamed(
        is: impl Into<TrackedString>,
        value_type: Option<Box<Node>>,
        doc: Option<impl Into<TrackedString>>,
    ) -> ParameterNode {
        let name = is.into().slice_to_end(1);
        ParameterNode::Unnamed(name, value_type, doc.map(|t| t.into()))
    }

    pub fn named(
        is: impl Into<TrackedString>,
        value_type: Option<Box<Node>>,
        doc: Option<impl Into<TrackedString>>,
    ) -> ParameterNode {
        let name = is.into().slice_to_end(1);
        ParameterNode::Named(name, value_type, doc.map(|t| t.into()))
    }

    pub fn generate(&self, ctx: &NodeContext) -> CrushResult<ParameterDefinition> {
        match self {
            ParameterNode::Parameter {
                name,
                parameter_type,
                default,
                documentation,
            } => Ok(ParameterDefinition::Normal(
                name.clone(),
                parameter_type
                    .as_ref()
                    .map(|t| t.compile_argument(ctx)?.unnamed_value())
                    .unwrap_or(Ok(ValueDefinition::Value(
                        ValueType::Any.into(),
                        ctx.source.subtrackedstring(name),
                    )))?,
                default
                    .as_ref()
                    .map(|d| d.compile_argument(ctx))
                    .transpose()?
                    .map(|a| a.unnamed_value())
                    .transpose()?,
                documentation.clone(),
            )),
            ParameterNode::Named(s, value_type, doc) => Ok(ParameterDefinition::Named {
                name: s.clone(),
                value_type: value_type
                    .as_ref()
                    .map(|t| t.compile_argument(ctx)?.unnamed_value())
                    .unwrap_or(Ok(ValueDefinition::Value(
                        ValueType::Any.into(),
                        ctx.source.subtrackedstring(s),
                    )))?,
                description: doc.clone(),
            }),
            ParameterNode::Unnamed(s, value_type, doc) => Ok(ParameterDefinition::Unnamed {
                name: s.clone(),
                value_type: value_type
                    .as_ref()
                    .map(|t| t.compile_argument(ctx)?.unnamed_value())
                    .unwrap_or(Ok(ValueDefinition::Value(
                        ValueType::Any.into(),
                        ctx.source.subtrackedstring(s),
                    )))?,
                description: doc.clone(),
            }),
            ParameterNode::Meta(k, v) => Ok(ParameterDefinition::Meta(k.clone(), v.clone())),
        }
    }
}
