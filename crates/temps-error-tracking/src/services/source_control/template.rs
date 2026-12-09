// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The template every issue opened from a group of a project follows, by a
//! person or by an alert rule: a title prefix, labels and a body footer, on
//! the project's `error_project_settings` row. A project without a row
//! opens issues as they are.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::{truncate_chars, MAX_ISSUE_TITLE_CHARS};
use crate::services::types::ErrorTrackingError;

/// Longest title prefix, in characters.
pub const MAX_TITLE_PREFIX_CHARS: usize = 50;
/// Most labels an issue is opened with.
pub const MAX_ISSUE_LABELS: usize = 10;
/// Longest label, in characters.
pub const MAX_LABEL_CHARS: usize = 50;
/// Longest body footer, in characters.
pub const MAX_BODY_FOOTER_CHARS: usize = 2000;

/// A project's issue template.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueTemplate {
    /// Put before every title, e.g. `[prod]`.
    pub title_prefix: Option<String>,
    /// Labels every issue is opened with.
    pub labels: Vec<String>,
    /// Markdown added at the end of every body.
    pub body_footer: Option<String>,
}

/// The title, body and labels an issue is opened with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedIssue {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

impl IssueTemplate {
    /// Trim the template and refuse values a provider would reject or that
    /// would change the meaning of a label list: blank or repeated labels,
    /// commas (GitLab reads them as separators), line breaks.
    pub fn normalized(self) -> Result<Self, ErrorTrackingError> {
        let invalid = |field: &str, reason: String| {
            ErrorTrackingError::Validation(format!("issue template {field} {reason}"))
        };
        let title_prefix = self
            .title_prefix
            .map(|prefix| prefix.trim().to_string())
            .filter(|prefix| !prefix.is_empty());
        if let Some(prefix) = &title_prefix {
            if prefix.chars().count() > MAX_TITLE_PREFIX_CHARS {
                return Err(invalid(
                    "title_prefix",
                    format!("is at most {MAX_TITLE_PREFIX_CHARS} characters"),
                ));
            }
            if prefix.chars().any(char::is_control) {
                return Err(invalid(
                    "title_prefix",
                    "cannot contain line breaks or control characters".into(),
                ));
            }
        }
        if self.labels.len() > MAX_ISSUE_LABELS {
            return Err(invalid(
                "labels",
                format!(
                    "has at most {MAX_ISSUE_LABELS} entries, got {}",
                    self.labels.len()
                ),
            ));
        }
        let mut labels: Vec<String> = Vec::with_capacity(self.labels.len());
        for label in self.labels {
            let label = label.trim().to_string();
            if label.is_empty() {
                return Err(invalid("labels", "cannot contain an empty label".into()));
            }
            if label.chars().count() > MAX_LABEL_CHARS {
                return Err(invalid(
                    "labels",
                    format!("'{label}' is longer than {MAX_LABEL_CHARS} characters"),
                ));
            }
            if label.contains(',') || label.chars().any(char::is_control) {
                return Err(invalid(
                    "labels",
                    format!("'{label}' cannot contain a comma or a line break"),
                ));
            }
            if !labels
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&label))
            {
                labels.push(label);
            }
        }
        let body_footer = self
            .body_footer
            .map(|footer| footer.trim().to_string())
            .filter(|footer| !footer.is_empty());
        if body_footer
            .as_ref()
            .is_some_and(|footer| footer.chars().count() > MAX_BODY_FOOTER_CHARS)
        {
            return Err(invalid(
                "body_footer",
                format!("is at most {MAX_BODY_FOOTER_CHARS} characters"),
            ));
        }
        Ok(Self {
            title_prefix,
            labels,
            body_footer,
        })
    }

    /// The issue to open from `title` and `body`: the prefix before the
    /// title (once, kept within the provider's title length), the footer
    /// after the body, and the labels.
    pub fn apply(&self, title: &str, body: &str) -> RenderedIssue {
        let title = match self.title_prefix.as_deref() {
            Some(prefix) if !title.starts_with(prefix) => {
                truncate_chars(&format!("{prefix} {title}"), MAX_ISSUE_TITLE_CHARS)
            }
            _ => title.to_string(),
        };
        let body = match self.body_footer.as_deref() {
            Some(footer) => format!("{}\n\n---\n\n{footer}\n", body.trim_end()),
            None => body.to_string(),
        };
        RenderedIssue {
            title,
            body,
            labels: self.labels.clone(),
        }
    }
}

/// The project's issue template; an empty one when it never set one.
pub async fn issue_template<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<IssueTemplate, ErrorTrackingError> {
    // Labels travel as JSON: the database driver here binds no arrays.
    let row = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT s.issue_title_prefix AS title_prefix, \
                    COALESCE(array_to_json(s.issue_labels)::text, '[]') AS labels, \
                    s.issue_body_footer AS body_footer \
             FROM projects p LEFT JOIN error_project_settings s ON s.project_id = p.id \
             WHERE p.id = $1",
            [project_id.into()],
        ))
        .await?
        .ok_or(ErrorTrackingError::ProjectNotFound { project_id })?;
    let labels: String = row.try_get("", "labels")?;
    let labels: Vec<String> = serde_json::from_str(&labels).map_err(|error| {
        ErrorTrackingError::Validation(format!(
            "the issue labels stored for project {project_id} are not a list of text: {error}"
        ))
    })?;
    Ok(IssueTemplate {
        title_prefix: row.try_get("", "title_prefix")?,
        labels,
        body_footer: row.try_get("", "body_footer")?,
    })
}

/// Save the project's issue template; issues opened from now on follow it.
pub async fn set_issue_template<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    template: IssueTemplate,
) -> Result<IssueTemplate, ErrorTrackingError> {
    let template = template.normalized()?;
    let labels = serde_json::to_string(&template.labels).map_err(|error| {
        ErrorTrackingError::Validation(format!(
            "the issue labels for project {project_id} could not be encoded: {error}"
        ))
    })?;
    let written = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_project_settings \
                 (project_id, issue_title_prefix, issue_labels, issue_body_footer) \
             SELECT id, $2, ARRAY(SELECT jsonb_array_elements_text($3::jsonb)), $4 \
             FROM projects WHERE id = $1 \
             ON CONFLICT (project_id) DO UPDATE \
             SET issue_title_prefix = EXCLUDED.issue_title_prefix, \
                 issue_labels = EXCLUDED.issue_labels, \
                 issue_body_footer = EXCLUDED.issue_body_footer, \
                 updated_at = NOW()",
            [
                project_id.into(),
                template.title_prefix.clone().into(),
                labels.into(),
                template.body_footer.clone().into(),
            ],
        ))
        .await?;
    if written.rows_affected() == 0 {
        return Err(ErrorTrackingError::ProjectNotFound { project_id });
    }
    Ok(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(prefix: Option<&str>, labels: &[&str], footer: Option<&str>) -> IssueTemplate {
        IssueTemplate {
            title_prefix: prefix.map(str::to_string),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            body_footer: footer.map(str::to_string),
        }
    }

    #[test]
    fn an_empty_template_leaves_the_issue_as_it_is() {
        let rendered = IssueTemplate::default().apply("TypeError: x is undefined", "body\n");
        assert_eq!(rendered.title, "TypeError: x is undefined");
        assert_eq!(rendered.body, "body\n");
        assert!(rendered.labels.is_empty());
    }

    #[test]
    fn the_template_prefixes_the_title_once_and_appends_the_footer() {
        let t = template(Some("[prod]"), &["bug", "from-temps"], Some("Owner: @team"));
        let rendered = t.apply("TypeError: x is undefined", "body\n");
        assert_eq!(rendered.title, "[prod] TypeError: x is undefined");
        assert_eq!(rendered.body, "body\n\n---\n\nOwner: @team\n");
        assert_eq!(rendered.labels, ["bug", "from-temps"]);
        // A title that already starts with the prefix is not prefixed again.
        assert_eq!(
            t.apply("[prod] already", "b").title,
            "[prod] already",
            "prefix applied twice"
        );
        // The prefixed title stays within the provider's length.
        let long = "x".repeat(MAX_ISSUE_TITLE_CHARS);
        assert_eq!(
            t.apply(&long, "b").title.chars().count(),
            MAX_ISSUE_TITLE_CHARS
        );
    }

    #[test]
    fn normalizing_trims_drops_blank_values_and_repeated_labels() {
        let t = template(Some("  "), &[" bug ", "Bug", "ui"], Some("  \n"))
            .normalized()
            .expect("valid");
        assert_eq!(t, template(None, &["bug", "ui"], None));
    }

    #[test]
    fn normalizing_refuses_values_a_provider_would_misread() {
        let too_many: Vec<String> = (0..=MAX_ISSUE_LABELS).map(|i| format!("l{i}")).collect();
        let cases = [
            template(Some(&"p".repeat(MAX_TITLE_PREFIX_CHARS + 1)), &[], None),
            template(Some("a\nb"), &[], None),
            template(None, &["a,b"], None),
            template(None, &[""], None),
            template(None, &[&"l".repeat(MAX_LABEL_CHARS + 1)], None),
            template(None, &[], Some(&"f".repeat(MAX_BODY_FOOTER_CHARS + 1))),
            IssueTemplate {
                labels: too_many,
                ..IssueTemplate::default()
            },
        ];
        for case in cases {
            let error = case.clone().normalized().expect_err("invalid template");
            assert!(
                matches!(error, ErrorTrackingError::Validation(ref m) if m.starts_with("issue template")),
                "{case:?}: {error}"
            );
        }
    }
}
