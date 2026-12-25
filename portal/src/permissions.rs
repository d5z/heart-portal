//! Shared resource decisions. Only the host supplies effective rules. A tool
//! may narrow an operation, but cannot supply an allow rule or confirmation.
pub(crate) mod chat;
pub(crate) mod operations;
mod store;
pub(crate) use store::access::{HostRun, AccessMode};
pub(crate) use store::devices::{Capability, DeviceChange, SiteRule};
pub(crate) use store::{file_identity, identity, WorkspaceImport};

#[derive(Clone, Copy)]
pub(crate) enum ToolChange<'a> {
    App(bool),
    Tools(&'a [String], bool),
}

pub(crate) type ToolUpdate<'a> = Option<(&'a str, i64, ToolChange<'a>)>;

#[derive(serde::Serialize)]
pub(crate) struct ToolChoice {
    #[serde(skip)]
    pub slot: String,
    #[serde(skip)]
    pub tools: std::collections::BTreeMap<String, bool>,
    pub id: String,
    pub revision: i64,
    pub enabled: bool,
}
impl ToolChoice {
    pub fn permit(&self) -> String {
        format!("{}:{}",self.id,self.revision)
    }
}
pub(crate) use store::{Answer, Store, Request, Entry, Existing, ReadFilter};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    Ask,
    Confirm,
    Deny,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Impact {
    Read,
    Create,
    Append,
    Modify,
    ProtectedReplace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Rule {
    Ask,
    Read,
    Edit,
    DenyEdit,
    Deny,
}

impl Impact {
    pub(crate) fn file_rule(self) -> Option<Rule> {
        match self {
            Self::Read => Some(Rule::Read),
            Self::Append | Self::Modify => Some(Rule::Edit),
            Self::Create | Self::ProtectedReplace => None,
        }
    }
}

/// One subject, purpose and resource. Supply applicable settings from the
/// closest object outwards. An unset object contributes no entry.
pub(crate) fn decide(impact: Impact, create_only: bool, rules: &[Rule]) -> Decision {
    if rules.contains(&Rule::Deny) || (create_only && impact != Impact::Create) {
        return Decision::Deny;
    }
    let no_edit = rules.contains(&Rule::DenyEdit);
    if no_edit && impact != Impact::Read {
        return Decision::Deny;
    }
    for rule in rules {
        match rule {
            Rule::DenyEdit => continue,
            Rule::Edit if no_edit => continue, // No implicit read from a blocked edit.
            Rule::Edit if impact == Impact::ProtectedReplace => return Decision::Confirm,
            Rule::Edit => return Decision::Allow,
            Rule::Read if impact == Impact::Read => return Decision::Allow,
            Rule::Read | Rule::Ask => return Decision::Ask,
            Rule::Deny => return Decision::Deny,
        }
    }
    Decision::Ask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_child_setting_shadows_inheritance_but_never_a_prohibition() {
        use Rule::*;
        assert_eq!(decide(Impact::Create, false, &[Read, Edit]), Decision::Ask);
        assert_eq!(decide(Impact::Read, false, &[Ask, Edit]), Decision::Ask);
        assert_eq!(decide(Impact::Append, false, &[Edit, Read]), Decision::Allow);
        assert_eq!(decide(Impact::Modify, false, &[Edit]), Decision::Allow);
        assert_eq!(decide(Impact::Modify, false, &[Read]), Decision::Ask);
        assert_eq!(decide(Impact::Modify, false, &[Deny]), Decision::Deny);
        assert_eq!(decide(Impact::ProtectedReplace, false, &[Edit]), Decision::Confirm);
        assert_eq!(decide(Impact::ProtectedReplace, false, &[Edit, DenyEdit]), Decision::Deny);
        assert_eq!(decide(Impact::Read, false, &[Edit, DenyEdit]), Decision::Ask);
        assert_eq!(decide(Impact::Read, false, &[Edit, DenyEdit, Read]), Decision::Allow);
        assert_eq!(decide(Impact::Read, false, &[Read, Deny]), Decision::Deny);
        assert_eq!(decide(Impact::Read, false, &[]), Decision::Ask);
    }

    #[test]
    fn a_new_file_only_assignment_cannot_use_other_edit_rights() {
        for impact in [Impact::Read, Impact::Append, Impact::Modify, Impact::ProtectedReplace] {
            assert_eq!(decide(impact, true, &[Rule::Edit]), Decision::Deny);
        }
        assert_eq!(decide(Impact::Create, true, &[Rule::Edit]), Decision::Allow);
        assert_eq!(decide(Impact::Create, true, &[]), Decision::Ask);
    }
}
