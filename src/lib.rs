//! Versioned extension boundary for custom semantic operator prototypes.

pub mod command;
pub mod filters;
pub mod operators;
pub mod parser;
pub mod report;
pub mod sampling;
pub mod span;
pub mod workspace;

pub mod extension {
    pub mod v1 {
        use std::{
            collections::{btree_map::Entry, BTreeMap},
            path::{Path, PathBuf},
        };

        use crate::span::{validate_range, RangeError};
        use serde::Serialize;

        pub struct OperatorContext<'a> {
            source: &'a str,
            file: &'a Path,
        }

        impl<'a> OperatorContext<'a> {
            pub fn source(&self) -> &'a str {
                self.source
            }

            pub fn file(&self) -> &'a Path {
                self.file
            }
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
        pub struct MutationCandidate {
            pub start_byte: usize,
            pub end_byte: usize,
            pub replacement: String,
            pub description: String,
        }

        pub trait SemanticOperator {
            fn id(&self) -> &'static str;

            fn discover(
                &self,
                context: &OperatorContext<'_>,
                syntax: &syn::File,
            ) -> Result<Vec<MutationCandidate>, String>;
        }

        /// A trusted, compile-time registry. It never changes the stock CLI registry.
        #[derive(Default)]
        pub struct OperatorRegistry {
            operators: BTreeMap<&'static str, Box<dyn SemanticOperator>>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
        pub struct RegisteredMutation {
            pub operator: String,
            pub original: String,
            #[serde(flatten)]
            pub candidate: MutationCandidate,
        }

        /// Discovery evidence only, not execution outcomes or the stock CLI report schema.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
        pub struct DiscoveryReport {
            pub format_version: u32,
            pub file: PathBuf,
            pub operators: Vec<String>,
            pub mutants: Vec<RegisteredMutation>,
        }

        impl OperatorRegistry {
            pub fn register(
                &mut self,
                operator: impl SemanticOperator + 'static,
            ) -> Result<(), String> {
                let id = operator.id();
                validate_operator_id(id)?;
                match self.operators.entry(id) {
                    Entry::Vacant(entry) => {
                        entry.insert(Box::new(operator));
                        Ok(())
                    }
                    Entry::Occupied(_) => {
                        Err(format!("extension operator {id} is already registered"))
                    }
                }
            }

            /// Returns no partial report if any registered operator fails validation.
            pub fn discover(
                &self,
                source: &str,
                file: impl Into<PathBuf>,
            ) -> Result<DiscoveryReport, String> {
                let file = file.into();
                // Validate source even when the registry is empty.
                syn::parse_file(source)
                    .map_err(|error| format!("cannot parse extension source: {error}"))?;
                let mut mutants = Vec::new();
                for (id, operator) in &self.operators {
                    for candidate in discover(operator.as_ref(), source, file.clone())? {
                        mutants.push(RegisteredMutation {
                            operator: (*id).to_owned(),
                            original: source[candidate.start_byte..candidate.end_byte].to_owned(),
                            candidate,
                        });
                    }
                }
                mutants.sort_by(|a, b| {
                    a.candidate
                        .start_byte
                        .cmp(&b.candidate.start_byte)
                        .then_with(|| a.candidate.end_byte.cmp(&b.candidate.end_byte))
                        .then_with(|| a.operator.cmp(&b.operator))
                        .then_with(|| a.candidate.replacement.cmp(&b.candidate.replacement))
                        .then_with(|| a.candidate.description.cmp(&b.candidate.description))
                });
                Ok(DiscoveryReport {
                    format_version: 1,
                    file,
                    operators: self.operators.keys().map(|id| (*id).to_owned()).collect(),
                    mutants,
                })
            }
        }

        fn validate_operator_id(id: &str) -> Result<(), String> {
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err("extension operator ID must contain only A-Z, 0-9, and '-'".into());
            }
            Ok(())
        }

        pub fn discover(
            operator: &dyn SemanticOperator,
            source: &str,
            file: impl Into<PathBuf>,
        ) -> Result<Vec<MutationCandidate>, String> {
            let id = operator.id();
            validate_operator_id(id)?;

            let syntax = syn::parse_file(source)
                .map_err(|error| format!("cannot parse source for extension {id}: {error}"))?;
            let file = file.into();
            let context = OperatorContext {
                source,
                file: &file,
            };
            let candidates = operator.discover(&context, &syntax)?;

            for candidate in &candidates {
                match validate_range(source, candidate.start_byte, candidate.end_byte) {
                    Ok(()) => {}
                    Err(RangeError::NotCharBoundary { .. }) => {
                        return Err(format!(
                            "extension {id} returned a non-UTF-8-boundary source range"
                        ));
                    }
                    Err(_) => {
                        return Err(format!("extension {id} returned an invalid source range"));
                    }
                }
            }

            Ok(candidates)
        }
    }
}
