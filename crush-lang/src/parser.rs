use crate::lang::ast::lexer::TokenizerMode::SkipComments;
use crate::lang::ast::lexer::{LanguageMode, TokenizerMode};
use crate::lang::ast::source::Source;
use crate::lang::ast::{JobListNode, NodeContext, check_nesting_depth, lexer::Lexer, token::Token};
/**
    The API for compiling Crush code into a `Vec<Job>`. Internally, this will tokenize the text,
    turn the token list into an AST, and finally compiling the AST into a list of jobs.
*/
use crate::lang::errors::{CrushError, CrushResult};
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use std::sync::Arc;
use parking_lot::Mutex;
/*
    The AST parser is written in `lalrpop`, and is located in the file `lalrparser.lalrpop`.
    There is a build rule that converts that into this file.
*/
lalrpop_mod!(#[allow(unused_variables)] pub lalrparser, "/lalrparser.rs");

fn close_quote(input: &str) -> String {
    let mut was_backslash = false;
    let mut current_quote = None;

    for ch in input.chars() {
        if was_backslash {
            was_backslash = false;
        } else {
            match (ch, current_quote) {
                ('\\', _) => was_backslash = true,
                ('\"', Some('\"')) => current_quote = None,
                ('\'', Some('\'')) => current_quote = None,
                ('\"', None) => current_quote = Some('\"'),
                ('\'', None) => current_quote = Some('\''),
                _ => {}
            }
        }
    }

    if let Some(missing_quote) = current_quote {
        format!("{}{}", input, missing_quote)
    } else {
        input.to_string()
    }
}

fn close_switch(input: &str) -> String {
    if input.ends_with("--") {
        format!("{}x", input)
    } else {
        input.to_string()
    }
}

#[derive(Clone)]
pub struct Parser {
    parser: Arc<Mutex<lalrparser::JobListParser>>,
    expr_parser: Arc<Mutex<lalrparser::ExprJobListParser>>,
}

impl Parser {
    /// Create a new parser
    pub fn new() -> Parser {
        Parser {
            parser: Arc::from(Mutex::new(lalrparser::JobListParser::new())),
            expr_parser: Arc::from(Mutex::new(lalrparser::ExprJobListParser::new())),
        }
    }

    /// Parse the given string into a `Vec<Job>`, that we can directly evaluate.
    pub fn parse(
        &self,
        source: &Source,
        env: &Scope,
        initial_mode: LanguageMode,
    ) -> CrushResult<Vec<Job>> {
        let ast = match self.ast(&source.text(), initial_mode) {
            Ok(jobs) => Ok(jobs),
            Err(err) => Err(err.with_source_fallback(source)),
        };
        let ast = ast?;
        // Must run before `compile()` (and transitively `validate()`/eval) ever walk
        // this tree recursively -- see `check_nesting_depth`'s own doc comment.
        check_nesting_depth(&ast, source)?;

        ast.compile(&NodeContext::new(env.clone(), source.clone()))
    }

    /// Return the abstract syntax tree (AST) for the supplied command. This is used by the
    /// completion engine.
    pub fn ast(&self, s: &str, initial_mode: LanguageMode) -> CrushResult<JobListNode> {
        let lex = Lexer::new(s, initial_mode, SkipComments);
        match initial_mode {
            LanguageMode::Command => Ok(self.parser.lock().parse(lex)?),
            LanguageMode::Expression => Ok(self.expr_parser.lock().parse(lex)?),
        }
    }

    /// Return the list of tokens making up this string. This is used by the syntax highlighting
    /// engine.
    pub fn tokenize(
        &self,
        s: &str,
        initial_mode: LanguageMode,
        tokenizer_mode: TokenizerMode,
    ) -> CrushResult<Vec<Token>> {
        let l = Lexer::new(s, initial_mode, tokenizer_mode);
        l.into_iter()
            .map(|item| item.map(|it| it.1).map_err(|e| CrushError::from(e)))
            .collect()
    }

    /**
    Takes a string and possibly appends a few characters at the end to make the string
    into a valid command. The intent of this command is to take a partial command
    during tab completion and generate a string that can be passed into an abstract
    syntax tree.
    */
    pub fn close_token(&self, input: &str) -> String {
        close_switch(&close_quote(input))
    }

    /**
    Takes a string and possibly appends a few characters at the end to make the string
    into a valid command. The intent of this command is to take a partial command
    during e.g. tab completion and generate a string that can be parsed into an abstract
    syntax tree.
    */
    pub fn close_command(&self, input: &str) -> CrushResult<String> {
        let input = self.close_token(input);
        let tokens = self.tokenize(&input, LanguageMode::Command, SkipComments)?;
        let mut stack = Vec::new();

        let mut needs_trailing_arg = false;

        for tok in &tokens {
            needs_trailing_arg = false;
            match tok {
                Token::Plus(_)
                | Token::Minus(_)
                | Token::Star(_)
                | Token::Slash(_)
                | Token::Mod(_)
                | Token::Rem(_)
                | Token::Bang(_)
                | Token::Equals(_)
                | Token::Declare(_)
                | Token::ComparisonOperator(_, _)
                | Token::UnaryOperator(_, _)
                | Token::LogicalOperator(_, _)
                | Token::Named(_)
                | Token::Unnamed(_)
                | Token::Pipe(_)
                | Token::MemberOperator(_)
                | Token::TypeAnnotationColon(_) => needs_trailing_arg = true,
                Token::SubStart(_) => {
                    stack.push(")");
                }
                Token::ExprModeStart(_) => {
                    stack.push(")");
                }
                Token::BlockStart(_) => {
                    stack.push("}");
                }
                Token::GetItemStart(_) => {
                    stack.push("]");
                }
                Token::SubEnd(_) | Token::BlockEnd(_) | Token::GetItemEnd(_) => {
                    stack.pop();
                }
                Token::QuotedString(_, _) => {}
                Token::String(_, _) => {}
                Token::Path(_, _) => {}
                Token::Glob(_, _) => {}
                Token::Identifier(_, _) => {}
                Token::Flag(_, _) => {}
                Token::SingleQuoted(_, _) => {}
                Token::Regex(_, _) => {}
                Token::Integer(_, _) => {}
                Token::Float(_, _) => {}
                Token::Duration(_, _) => {}
                Token::Separator(_, _) => {}
                Token::For(_) => {}
                Token::While(_) => {}
                Token::Loop(_) => {}
                Token::If(_) => {}
                Token::Else(_) => {}
                Token::Match(_) => {}
                Token::Default(_) => {}
                Token::Class(_) => {}
                Token::Mixin(_) => {}
                Token::Try(_) => {}
                Token::Catch(_) => {}
                Token::Return(_) => {}
                Token::Break(_) => {}
                Token::Continue(_) => {}
                Token::Comment(_, _) => {}
                Token::Background(_) => {}
            }
        }
        stack.reverse();

        Ok(format!(
            "{}{}{}",
            input,
            if needs_trailing_arg { " x" } else { "" },
            stack.join("")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::any_str::AnyStr;
    use crate::lang::ast::location::Location;

    fn p() -> Parser {
        Parser::new()
    }

    #[test]
    fn check_simple_tokens() {
        let tok = p()
            .tokenize("{aaa}\n", LanguageMode::Command, SkipComments)
            .unwrap();
        assert_eq!(
            tok,
            vec![
                Token::BlockStart(Location::from(0)),
                Token::String(AnyStr::Borrowed("aaa"), Location::new(1, 4)),
                Token::BlockEnd(Location::from(4)),
                Token::Separator(AnyStr::Borrowed("\n"), Location::from(5)),
            ]
        );
    }

    #[test]
    fn check_expression_tokens() {
        let tok = p()
            .tokenize("(foo(5, 3.3))\n", LanguageMode::Command, SkipComments)
            .unwrap();
        assert_eq!(
            tok,
            vec![
                Token::ExprModeStart(Location::new(0, 1)),
                Token::String(AnyStr::Borrowed("foo"), Location::new(1, 4)),
                Token::ExprModeStart(Location::from(4)),
                Token::Integer(AnyStr::Borrowed("5"), Location::from(5)),
                Token::Separator(AnyStr::Borrowed(","), Location::from(6)),
                Token::Float(AnyStr::Borrowed("3.3"), Location::new(8, 11)),
                Token::SubEnd(Location::from(11)),
                Token::SubEnd(Location::from(12)),
                Token::Separator(AnyStr::Borrowed("\n"), Location::from(13)),
            ]
        );
    }

    #[test]
    fn check_token_offsets() {
        let tok = p()
            .tokenize("123:123.4 foo=\"bar\"", LanguageMode::Command, SkipComments)
            .unwrap();
        assert_eq!(tok.len(), 6);
        assert_eq!(tok[0].location(), Location::new(0, 3));
        assert_eq!(tok[1].location(), Location::new(3usize, 4usize));
        assert_eq!(tok[2].location(), Location::new(4usize, 9usize));
        assert_eq!(tok[3].location(), Location::new(10usize, 13usize));
        assert_eq!(tok[4].location(), Location::new(13usize, 14usize));
        assert_eq!(tok[5].location(), Location::new(14usize, 19usize));
    }

    #[test]
    fn check_token_newline() {
        let tok = p()
            .tokenize("123# comment\nggg", LanguageMode::Command, SkipComments)
            .unwrap();
        assert_eq!(tok.len(), 3);
        assert_eq!(tok[0].location(), Location::new(0usize, 3usize));
        assert_eq!(tok[1].location(), Location::new(12usize, 13usize));
        assert_eq!(tok[2].location(), Location::new(13usize, 16usize));
    }

    #[test]
    fn close_command_test() {
        let p = Parser::new();
        assert_eq!(p.close_command("a --").unwrap(), "a --x");
        assert_eq!(p.close_command("a:").unwrap(), "a: x");
        assert_eq!(p.close_command("a |").unwrap(), "a | x");
        assert_eq!(p.close_command("x [a").unwrap(), "x [a]");
        assert_eq!(p.close_command("x (a").unwrap(), "x (a)");
        assert_eq!(p.close_command("x $(a").unwrap(), "x $(a)");
        assert_eq!(p.close_command("x {a").unwrap(), "x {a}");
        assert_eq!(
            p.close_command("x (a) {b} {c (d) (e").unwrap(),
            "x (a) {b} {c (d) (e)}"
        );
        assert_eq!(p.close_command("a b=").unwrap(), "a b= x");
        assert_eq!(p.close_command("a \"").unwrap(), "a \"\"");
    }

    /// The AST parsed from `source` (in command mode), with every location removed, so
    /// two spellings of the same program compare equal.
    fn shape(source: &str) -> String {
        let ast = p().ast(source, LanguageMode::Command).unwrap();
        let locations = regex::Regex::new(r"Location \{ start: \d+, end: \d+ \}").unwrap();
        locations.replace_all(&format!("{:?}", ast), "L").to_string()
    }

    /// In expression mode, a `-` with a digit after it is a negative literal where an
    /// operand may start, and the binary minus right after one.
    #[test]
    fn minus_before_a_digit_is_a_sign_only_where_an_operand_starts() {
        for subtraction in ["($x-1)", "($x - 1)", "($x -1)", "(a - 1)", "(a -1)", "(10-1)", "((1)-2)", "($f()-1)", "([1]-1)"] {
            let ast = shape(subtraction);
            assert!(ast.contains("__sub__"), "`{}` doesn't subtract: {}", subtraction, ast);
            assert!(!ast.contains("\"-1\"") && !ast.contains("\"-2\""), "`{}` has a negative literal: {}", subtraction, ast);
        }
        for literal in ["(-1)", "(2 * -1)", "(f(-1))", "([-1])", "(a = -1)", "(!-1)", "(1 - -1)"] {
            let ast = shape(literal);
            assert!(ast.contains("Integer(") && ast.contains("\"-1\""), "`{}` has no -1 literal: {}", literal, ast);
            assert!(!ast.contains("__neg__"), "`{}` negates: {}", literal, ast);
        }
        assert!(shape("(-1.5)").contains("\"-1.5\""));
        assert!(shape("(-3s)").contains("\"-3s\""));
        // Not a digit: still the unary minus.
        assert!(shape("(-$x)").contains("__neg__"));
        assert!(shape("(-(1))").contains("__neg__"));
        // Command mode is unchanged: a bare `-1` is a flag there.
        assert!(!shape("echo -1").contains("Integer("));
        // The most negative integer is a literal, whose magnitude alone wouldn't fit.
        assert!(shape("(-170141183460469231731687303715884105728)").contains("\"-170141183460469231731687303715884105728\""));
    }

    #[test]
    fn class_expr_desugars_to_the_command_mode_class_invocation() {
        assert_eq!(
            shape("(class {|$x: $float $y: $float = 0.0| dimensions 2\n helper $a_mixin.make\n same {|$o: $self|}})"),
            shape("$($global.types.class {|$x: $float $y: $float = 0.0| dimensions 2\n helper $a_mixin.make\n same {|$o: $self|}})"),
        );
    }

    #[test]
    fn class_expr_takes_named_arguments() {
        assert_eq!(
            shape("(class mixins=$m_mixin {|$major: $integer|\n cmp {|$o|}\n})"),
            shape("$($global.types.class mixins=$m_mixin {|$major: $integer|\n cmp {|$o|}\n})"),
        );
    }

    #[test]
    fn class_expr_mixin_with_several_named_arguments() {
        assert_eq!(
            shape("(mixin requires={|$cmp: $command|} mixins=$a_mixin {\n max {|$o: $self|}\n})"),
            shape("$($global.types.mixin requires={|$cmp: $command|} mixins=$a_mixin {\n max {|$o: $self|}\n})"),
        );
    }

    #[test]
    fn class_expr_with_an_empty_body() {
        assert_eq!(shape("(mixin {})"), shape("$($global.types.mixin {})"));
        assert_eq!(shape("(class {|$x: $float|})"), shape("$($global.types.class {|$x: $float|})"));
    }

    #[test]
    fn class_expr_keywords_stay_ordinary_words_elsewhere() {
        // Member access and named arguments.
        assert_eq!(shape("($x.class)"), shape("$($global.types.val $x.class)"));
        assert_eq!(shape("($x.mixin)"), shape("$($global.types.val $x.mixin)"));
        assert_eq!(shape("($struct.of(class=1, mixin=2))"), shape("$($struct.of class=1 mixin=2)"));
        // Command mode has no keywords at all.
        assert!(shape("$(class {|$x: $float|})").contains("String(TrackedString { string: \"class\""));
    }

    #[test]
    fn close_quote_test() {
        assert_eq!(close_quote(""), "");
        assert_eq!(close_quote("a"), "a");
        assert_eq!(close_quote("\"a"), "\"a\"");
        assert_eq!(close_quote("\"a'"), "\"a'\"");
        assert_eq!(close_quote("\"a\\\""), "\"a\\\"\"");
        assert_eq!(close_quote("'"), "''");
        assert_eq!(close_quote("'a"), "'a'");
        assert_eq!(close_quote("'a\""), "'a\"'");
        assert_eq!(close_quote("'a\\'"), "'a\\''");
    }
}
