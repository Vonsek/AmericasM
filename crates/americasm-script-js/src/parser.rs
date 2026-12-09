//! Clean-room recursive-descent AST parser for the sandboxed AmericasM JS-subset runtime.

#![forbid(unsafe_code)]

use std::sync::Arc;

use crate::lexer::{Token, TokenKind, tokenize};

const MAX_PARSE_DEPTH: usize = 64;

#[derive(Clone, Debug)]
pub enum Stmt {
    VarDecl {
        name: String,
        init: Option<Expr>,
        is_const: bool,
    },
    FuncDecl {
        name: String,
        params: Arc<[String]>,
        body: Arc<[Stmt]>,
    },
    Return(Option<Expr>),
    If {
        cond: Expr,
        then_branch: Vec<Stmt>,
        else_branch: Option<Vec<Stmt>>,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Expr>,
        body: Vec<Stmt>,
    },
    ForOf {
        var_name: String,
        iterable: Expr,
        body: Vec<Stmt>,
    },
    Break,
    Continue,
    Block(Vec<Stmt>),
    Expr(Expr),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnaryOp {
    Neg,
    Not,
    Typeof,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    StrictEq,
    Ne,
    StrictNe,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Ident(String),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Function {
        params: Arc<[String]>,
        body: Arc<[Stmt]>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Assign {
        op: AssignOp,
        target: Box<Expr>,
        value: Box<Expr>,
    },
    Update {
        target: Box<Expr>,
        inc: bool,
        prefix: bool,
    },
    Member {
        object: Box<Expr>,
        property: String,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
}

pub fn parse_program(src: &str) -> Result<Vec<Stmt>, String> {
    let tokens = tokenize(src)?;
    let mut parser = Parser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let mut stmts = Vec::new();
    while !parser.at_eof() {
        while parser.eat(&TokenKind::Semicolon) {}
        if parser.at_eof() {
            break;
        }
        stmts.push(parser.parse_stmt()?);
    }
    Ok(stmts)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.pos + offset).min(self.tokens.len() - 1)]
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &TokenKind) -> bool {
        if &self.peek().kind == expected {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &TokenKind) -> Result<(), String> {
        let tok = self.peek();
        if &tok.kind == expected {
            self.advance();
            Ok(())
        } else {
            Err(format!(
                "line {}: expected {:?}, got {:?}",
                tok.line, expected, tok.kind
            ))
        }
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            other => Err(format!(
                "line {}: expected identifier, got {:?}",
                tok.line, other
            )),
        }
    }

    fn enter_depth(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            return Err(format!(
                "line {}: maximum nesting depth ({MAX_PARSE_DEPTH}) exceeded",
                self.peek().line
            ));
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        self.enter_depth()?;
        let res = self.parse_stmt_inner();
        self.leave_depth();
        res
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, String> {
        match &self.peek().kind {
            TokenKind::Let | TokenKind::Const | TokenKind::Var => self.parse_var_decl(true),
            TokenKind::Function => self.parse_func_decl(),
            TokenKind::Return => {
                self.advance();
                let expr = if matches!(
                    self.peek().kind,
                    TokenKind::Semicolon | TokenKind::RBrace | TokenKind::Eof
                ) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.eat(&TokenKind::Semicolon);
                Ok(Stmt::Return(expr))
            }
            TokenKind::If => self.parse_if(),
            TokenKind::While => self.parse_while(),
            TokenKind::For => self.parse_for(),
            TokenKind::Break => {
                self.advance();
                self.eat(&TokenKind::Semicolon);
                Ok(Stmt::Break)
            }
            TokenKind::Continue => {
                self.advance();
                self.eat(&TokenKind::Semicolon);
                Ok(Stmt::Continue)
            }
            TokenKind::LBrace => Ok(Stmt::Block(self.parse_block()?)),
            _ => {
                let expr = self.parse_expr()?;
                self.eat(&TokenKind::Semicolon);
                Ok(Stmt::Expr(expr))
            }
        }
    }

    fn parse_var_decl(&mut self, consume_semi: bool) -> Result<Stmt, String> {
        let kw = self.advance();
        let is_const = matches!(kw.kind, TokenKind::Const);
        let name = self.expect_ident()?;
        let init = if self.eat(&TokenKind::Assign) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if consume_semi {
            self.eat(&TokenKind::Semicolon);
        }
        Ok(Stmt::VarDecl {
            name,
            init,
            is_const,
        })
    }

    fn parse_func_decl(&mut self) -> Result<Stmt, String> {
        self.expect(&TokenKind::Function)?;
        let name = self.expect_ident()?;
        let params = self.parse_param_list()?;
        let body = self.parse_block()?;
        Ok(Stmt::FuncDecl {
            name,
            params: params.into(),
            body: body.into(),
        })
    }

    fn parse_param_list(&mut self) -> Result<Vec<String>, String> {
        self.expect(&TokenKind::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek().kind, TokenKind::RParen | TokenKind::Eof) {
            params.push(self.expect_ident()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(params)
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, TokenKind::RBrace | TokenKind::Eof) {
            while self.eat(&TokenKind::Semicolon) {}
            if matches!(self.peek().kind, TokenKind::RBrace | TokenKind::Eof) {
                break;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(stmts)
    }

    fn parse_if(&mut self) -> Result<Stmt, String> {
        self.expect(&TokenKind::If)?;
        self.expect(&TokenKind::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        let then_branch = if matches!(self.peek().kind, TokenKind::LBrace) {
            self.parse_block()?
        } else {
            vec![self.parse_stmt()?]
        };
        let else_branch = if self.eat(&TokenKind::Else) {
            if matches!(self.peek().kind, TokenKind::LBrace) {
                Some(self.parse_block()?)
            } else {
                Some(vec![self.parse_stmt()?])
            }
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_branch,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> Result<Stmt, String> {
        self.expect(&TokenKind::While)?;
        self.expect(&TokenKind::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        let body = if matches!(self.peek().kind, TokenKind::LBrace) {
            self.parse_block()?
        } else {
            vec![self.parse_stmt()?]
        };
        Ok(Stmt::While { cond, body })
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.expect(&TokenKind::For)?;
        self.expect(&TokenKind::LParen)?;

        // Check for `for (let x of expr)` / `for (const x of expr)` / `for (var x of expr)`
        if matches!(
            self.peek().kind,
            TokenKind::Let | TokenKind::Const | TokenKind::Var
        ) && matches!(self.peek_at(1).kind, TokenKind::Ident(_))
            && matches!(self.peek_at(2).kind, TokenKind::Of)
        {
            self.advance(); // let/const/var
            let var_name = self.expect_ident()?;
            self.expect(&TokenKind::Of)?;
            let iterable = self.parse_expr()?;
            self.expect(&TokenKind::RParen)?;
            let body = if matches!(self.peek().kind, TokenKind::LBrace) {
                self.parse_block()?
            } else {
                vec![self.parse_stmt()?]
            };
            return Ok(Stmt::ForOf {
                var_name,
                iterable,
                body,
            });
        }

        let init = if self.eat(&TokenKind::Semicolon) {
            None
        } else if matches!(
            self.peek().kind,
            TokenKind::Let | TokenKind::Const | TokenKind::Var
        ) {
            let decl = self.parse_var_decl(false)?;
            self.expect(&TokenKind::Semicolon)?;
            Some(Box::new(decl))
        } else {
            let e = self.parse_expr()?;
            self.expect(&TokenKind::Semicolon)?;
            Some(Box::new(Stmt::Expr(e)))
        };

        let cond = if self.eat(&TokenKind::Semicolon) {
            None
        } else {
            let e = self.parse_expr()?;
            self.expect(&TokenKind::Semicolon)?;
            Some(e)
        };

        let step = if matches!(self.peek().kind, TokenKind::RParen) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&TokenKind::RParen)?;

        let body = if matches!(self.peek().kind, TokenKind::LBrace) {
            self.parse_block()?
        } else {
            vec![self.parse_stmt()?]
        };
        Ok(Stmt::For {
            init,
            cond,
            step,
            body,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.enter_depth()?;
        let res = self.parse_assignment();
        self.leave_depth();
        res
    }

    fn parse_assignment(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek().kind {
            TokenKind::Assign => Some(AssignOp::Assign),
            TokenKind::PlusAssign => Some(AssignOp::AddAssign),
            TokenKind::MinusAssign => Some(AssignOp::SubAssign),
            TokenKind::StarAssign => Some(AssignOp::MulAssign),
            TokenKind::SlashAssign => Some(AssignOp::DivAssign),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            self.enter_depth()?;
            let rhs = self.parse_assignment();
            self.leave_depth();
            let rhs = rhs?;
            Ok(Expr::Assign {
                op,
                target: Box::new(lhs),
                value: Box::new(rhs),
            })
        } else {
            Ok(lhs)
        }
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_or()?;
        if self.eat(&TokenKind::Question) {
            self.enter_depth()?;
            let res = (|| {
                let then_expr = self.parse_expr()?;
                self.expect(&TokenKind::Colon)?;
                let else_expr = self.parse_ternary()?;
                Ok(Expr::Ternary {
                    cond: Box::new(cond),
                    then_expr: Box::new(then_expr),
                    else_expr: Box::new(else_expr),
                })
            })();
            self.leave_depth();
            res
        } else {
            Ok(cond)
        }
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_and()?;
        while self.eat(&TokenKind::OrOr) {
            self.enter_depth()?;
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_equality()?;
        while self.eat(&TokenKind::AndAnd) {
            self.enter_depth()?;
            let right = self.parse_equality()?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_comparison()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::EqEq => BinaryOp::Eq,
                TokenKind::EqEqEq => BinaryOp::StrictEq,
                TokenKind::BangEq => BinaryOp::Ne,
                TokenKind::BangEqEq => BinaryOp::StrictNe,
                _ => break,
            };
            self.advance();
            self.enter_depth()?;
            let right = self.parse_comparison()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Lt => BinaryOp::Lt,
                TokenKind::Le => BinaryOp::Le,
                TokenKind::Gt => BinaryOp::Gt,
                TokenKind::Ge => BinaryOp::Ge,
                _ => break,
            };
            self.advance();
            self.enter_depth()?;
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            self.enter_depth()?;
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            self.enter_depth()?;
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        self.depth = start_depth;
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        match self.peek().kind {
            TokenKind::Minus | TokenKind::Bang | TokenKind::Typeof => {
                let op = match self.peek().kind {
                    TokenKind::Minus => UnaryOp::Neg,
                    TokenKind::Bang => UnaryOp::Not,
                    TokenKind::Typeof => UnaryOp::Typeof,
                    _ => unreachable!(),
                };
                self.advance();
                self.enter_depth()?;
                let expr = self.parse_unary();
                self.leave_depth();
                Ok(Expr::Unary {
                    op,
                    expr: Box::new(expr?),
                })
            }
            TokenKind::PlusPlus => {
                self.advance();
                let target = self.parse_postfix()?;
                Ok(Expr::Update {
                    target: Box::new(target),
                    inc: true,
                    prefix: true,
                })
            }
            TokenKind::MinusMinus => {
                self.advance();
                let target = self.parse_postfix()?;
                Ok(Expr::Update {
                    target: Box::new(target),
                    inc: false,
                    prefix: true,
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let start_depth = self.depth;
        let mut expr = self.parse_primary()?;
        loop {
            if matches!(
                self.peek().kind,
                TokenKind::Dot
                    | TokenKind::LBracket
                    | TokenKind::LParen
                    | TokenKind::PlusPlus
                    | TokenKind::MinusMinus
            ) {
                self.enter_depth()?;
            }
            match self.peek().kind {
                TokenKind::Dot => {
                    self.advance();
                    let prop = self.expect_ident_or_keyword()?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property: prop,
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let idx = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(idx),
                    };
                }
                TokenKind::LParen => {
                    self.advance();
                    let mut args = Vec::new();
                    while !matches!(self.peek().kind, TokenKind::RParen | TokenKind::Eof) {
                        args.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen)?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                    };
                }
                TokenKind::PlusPlus => {
                    self.advance();
                    expr = Expr::Update {
                        target: Box::new(expr),
                        inc: true,
                        prefix: false,
                    };
                }
                TokenKind::MinusMinus => {
                    self.advance();
                    expr = Expr::Update {
                        target: Box::new(expr),
                        inc: false,
                        prefix: false,
                    };
                }
                _ => break,
            }
        }
        self.depth = start_depth;
        Ok(expr)
    }

    fn expect_ident_or_keyword(&mut self) -> Result<String, String> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            TokenKind::Of => Ok("of".to_owned()),
            TokenKind::Return => Ok("return".to_owned()),
            TokenKind::If => Ok("if".to_owned()),
            TokenKind::For => Ok("for".to_owned()),
            TokenKind::While => Ok("while".to_owned()),
            other => Err(format!(
                "line {}: expected property name, got {:?}",
                tok.line, other
            )),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        // Check for single-param arrow function: `x => ...`
        if let TokenKind::Ident(_) = self.peek().kind
            && matches!(self.peek_at(1).kind, TokenKind::Arrow)
        {
            let param = self.expect_ident()?;
            self.expect(&TokenKind::Arrow)?;
            let body = self.parse_arrow_body()?;
            return Ok(Expr::Function {
                params: vec![param].into(),
                body: body.into(),
            });
        }

        // Check for parenthesized arrow function: `(a, b) => ...` or `() => ...`
        if matches!(self.peek().kind, TokenKind::LParen) && self.is_arrow_params() {
            let params = self.parse_param_list()?;
            self.expect(&TokenKind::Arrow)?;
            let body = self.parse_arrow_body()?;
            return Ok(Expr::Function {
                params: params.into(),
                body: body.into(),
            });
        }

        let tok = self.advance();
        match tok.kind {
            TokenKind::Null | TokenKind::Undefined => Ok(Expr::Null),
            TokenKind::True => Ok(Expr::Bool(true)),
            TokenKind::False => Ok(Expr::Bool(false)),
            TokenKind::Int(n) => Ok(Expr::Int(n)),
            TokenKind::Float(f) => Ok(Expr::Float(f)),
            TokenKind::Str(s) => Ok(Expr::Str(s.into())),
            TokenKind::Ident(s) => Ok(Expr::Ident(s)),
            TokenKind::LParen => {
                let e = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(e)
            }
            TokenKind::LBracket => {
                let mut items = Vec::new();
                while !matches!(self.peek().kind, TokenKind::RBracket | TokenKind::Eof) {
                    items.push(self.parse_expr()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBracket)?;
                Ok(Expr::Array(items))
            }
            TokenKind::LBrace => {
                let mut props = Vec::new();
                while !matches!(self.peek().kind, TokenKind::RBrace | TokenKind::Eof) {
                    let key_tok = self.advance();
                    let key = match key_tok.kind {
                        TokenKind::Ident(s) | TokenKind::Str(s) => s,
                        TokenKind::Int(n) => n.to_string(),
                        other => {
                            return Err(format!(
                                "line {}: expected object key, got {:?}",
                                key_tok.line, other
                            ));
                        }
                    };
                    self.expect(&TokenKind::Colon)?;
                    let val = self.parse_expr()?;
                    props.push((key, val));
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBrace)?;
                Ok(Expr::Object(props))
            }
            TokenKind::Function => {
                // Optional function expression name
                if matches!(self.peek().kind, TokenKind::Ident(_)) {
                    self.advance();
                }
                let params = self.parse_param_list()?;
                let body = self.parse_block()?;
                Ok(Expr::Function {
                    params: params.into(),
                    body: body.into(),
                })
            }
            other => Err(format!(
                "line {}: unexpected token {:?}",
                tok.line, other
            )),
        }
    }

    fn is_arrow_params(&self) -> bool {
        let mut i = 1usize;
        loop {
            match &self.peek_at(i).kind {
                TokenKind::RParen => {
                    return matches!(self.peek_at(i + 1).kind, TokenKind::Arrow);
                }
                TokenKind::Ident(_) => {
                    i += 1;
                    if matches!(self.peek_at(i).kind, TokenKind::Comma) {
                        i += 1;
                    }
                }
                _ => return false,
            }
        }
    }

    fn parse_arrow_body(&mut self) -> Result<Vec<Stmt>, String> {
        if matches!(self.peek().kind, TokenKind::LBrace) {
            self.parse_block()
        } else {
            let expr = self.parse_expr()?;
            Ok(vec![Stmt::Return(Some(expr))])
        }
    }
}
