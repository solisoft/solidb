//! Expression parsing methods for SDBQL.
//!
//! This module contains methods for parsing SDBQL expressions, organized into:
//! - `precedence`: Operator precedence chain (ternary → logical → bitwise → comparison → arithmetic)
//! - `operators`: Comparison and binary operator parsing
//! - `primary`: Primary expressions, postfix operations, field access
//! - `special`: Special constructs (CASE, lambda, window, template, object, array)

mod operators;
mod precedence;
mod primary;
mod special;

use crate::error::{DbError, DbResult};
use crate::sdbql::ast::Expression;
use crate::sdbql::lexer::Token;
use crate::sdbql::parser::Parser;

impl Parser {
    /// Entry point for expression parsing
    pub fn parse_expression(&mut self) -> DbResult<Expression> {
        self.check_depth()?;
        let result = self.parse_ternary_expression();
        self.leave_depth();
        result
    }
}

// ============================================================================
// Helper functions for code deduplication
// ============================================================================

impl Parser {
    /// Parse function call arguments: (arg1, arg2, ...)
    /// Assumes the opening '(' has already been consumed.
    /// Returns the list of argument expressions.
    pub(super) fn parse_function_call_args(&mut self) -> DbResult<Vec<Expression>> {
        self.with_in_allowed(|p| p.parse_function_call_args_inner())
    }

    fn parse_function_call_args_inner(&mut self) -> DbResult<Vec<Expression>> {
        let mut args = Vec::new();

        while !matches!(self.current_token(), Token::RightParen | Token::Eof) {
            args.push(self.parse_expression()?);

            if matches!(self.current_token(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(Token::RightParen)?;
        Ok(args)
    }

    /// The field name an identifier token stands for. A keyword is a field
    /// name too, as it was written (`d.order`, `ds[*].order`, though ORDER
    /// and SORT are one token): read it with [`Self::keyword_as_written`].
    pub(super) fn token_to_field_name(token: &Token) -> Option<String> {
        match token {
            Token::Identifier(name) => Some(name.clone()),
            _ => None,
        }
    }

    /// Get field name from current token - handles both identifiers and keywords
    pub(super) fn get_field_name(&self) -> Option<String> {
        // A keyword is a field name as it was written: `d.order` is the
        // field `order`, though ORDER and SORT are one token.
        if let Some(word) = self.keyword_as_written() {
            return Some(word.to_string());
        }
        Self::token_to_field_name(self.current_token())
    }

    /// The current token's text when it is a keyword.
    pub(super) fn keyword_as_written(&self) -> Option<&str> {
        self.words.get(self.position)?.as_deref()
    }

    /// Parse a keyword token as a function call.
    /// Used for tokens like COUNT, LEFT, RIGHT that can be both keywords and functions.
    /// Returns the function call expression if followed by '(', otherwise returns an error.
    pub(super) fn parse_keyword_as_function(&mut self, name: &str) -> DbResult<Expression> {
        self.advance(); // consume the keyword token

        if matches!(self.current_token(), Token::LeftParen) {
            self.advance(); // consume '('
            let args = self.parse_function_call_args()?;

            // Check for OVER clause - if present, this is a window function
            if matches!(self.current_token(), Token::Over) {
                return self.parse_window_function(name.to_string(), args);
            }

            Ok(Expression::FunctionCall {
                name: name.to_string(),
                args,
            })
        } else {
            Err(DbError::ParseError(format!("Expected '(' after {}", name)))
        }
    }

    /// Parse a keyword token as a function call without window function support.
    /// Used for LEFT/RIGHT which don't support OVER clauses.
    pub(super) fn parse_keyword_as_function_no_window(
        &mut self,
        name: &str,
        error_msg: &str,
    ) -> DbResult<Expression> {
        self.advance(); // consume the keyword token

        if matches!(self.current_token(), Token::LeftParen) {
            self.advance(); // consume '('
            let args = self.parse_function_call_args()?;

            Ok(Expression::FunctionCall {
                name: name.to_string(),
                args,
            })
        } else {
            Err(DbError::ParseError(error_msg.to_string()))
        }
    }
}
