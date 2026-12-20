//! Find out what each folder is for.

use imap_proto::NameAttribute;

use super::FolderInfo;
use crate::models::FolderRole;

/// A folder as the server lists it.
pub(super) struct Named {
    pub(super) name: String,
    pub(super) delimiter: String,
    pub(super) declared: Option<Declared>,
    pub(super) selectable: bool,
}

/// What the server says about a folder (RFC 6154, RFC 8457).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Declared {
    Role(FolderRole),
    /// It shows starred or important mail of other folders.
    View,
}

pub(super) fn declared(attributes: &[NameAttribute<'_>]) -> Option<Declared> {
    attributes.iter().find_map(|attribute| {
        Some(match attribute {
            NameAttribute::All => Declared::Role(FolderRole::All),
            NameAttribute::Archive => Declared::Role(FolderRole::Archive),
            NameAttribute::Drafts => Declared::Role(FolderRole::Drafts),
            NameAttribute::Junk => Declared::Role(FolderRole::Spam),
            NameAttribute::Sent => Declared::Role(FolderRole::Sent),
            NameAttribute::Trash => Declared::Role(FolderRole::Trash),
            NameAttribute::Flagged => Declared::View,
            NameAttribute::Extension(name) if name.eq_ignore_ascii_case("\\Important") => {
                Declared::View
            }
            _ => return None,
        })
    })
}

/// Role that the usual English names suggest, for servers that declare none.
fn suggested(leaf: &str) -> Option<FolderRole> {
    match leaf.to_ascii_lowercase().as_str() {
        "sent" | "sent items" | "sent mail" | "sent messages" => Some(FolderRole::Sent),
        "drafts" => Some(FolderRole::Drafts),
        "trash" | "deleted items" | "deleted messages" | "bin" => Some(FolderRole::Trash),
        "archive" | "archives" => Some(FolderRole::Archive),
        "all mail" => Some(FolderRole::All),
        "spam" | "junk" | "junk e-mail" | "junk email" => Some(FolderRole::Spam),
        _ => None,
    }
}

/// Give each folder a role, and each role to one folder. A declared role wins
/// over a name, and a folder at the top wins over one inside another.
///
/// Views are left out when one folder has all mail: the same messages would
/// be downloaded again.
pub(super) fn assign(mut folders: Vec<Named>) -> Vec<FolderInfo> {
    let all = Some(Declared::Role(FolderRole::All));
    if folders.iter().any(|folder| folder.declared == all) {
        folders.retain(|folder| folder.declared != Some(Declared::View));
    }

    let mut wishes = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        let path: Vec<&str> = match folder.delimiter.as_str() {
            "" => vec![&folder.name],
            delimiter => folder.name.split(delimiter).collect(),
        };
        if folder.name.eq_ignore_ascii_case("inbox") {
            wishes.push((0, 0, index, FolderRole::Inbox));
        } else if let Some(Declared::Role(role)) = folder.declared {
            wishes.push((0, path.len(), index, role));
        } else if let Some(role) = path.last().and_then(|leaf| suggested(leaf)) {
            wishes.push((1, path.len(), index, role));
        }
    }
    wishes.sort_unstable_by_key(|(source, depth, index, _)| (*source, *depth, *index));

    let mut roles = vec![FolderRole::Custom; folders.len()];
    for (_, _, index, role) in wishes {
        if !roles.contains(&role) {
            roles[index] = role;
        }
    }
    let with_role = folders.into_iter().zip(roles);
    with_role
        .map(|(folder, role)| FolderInfo {
            name: folder.name,
            delimiter: folder.delimiter,
            role,
            selectable: folder.selectable,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assigned(
        delimiter: &str,
        folders: &[(&str, Option<Declared>)],
    ) -> Vec<(String, FolderRole)> {
        let named = folders.iter().map(|(name, declared)| Named {
            name: (*name).into(),
            delimiter: delimiter.into(),
            declared: *declared,
            selectable: true,
        });
        let roles = assign(named.collect());
        roles.into_iter().map(|f| (f.name, f.role)).collect()
    }

    fn pairs(expected: &[(&str, FolderRole)]) -> Vec<(String, FolderRole)> {
        let owned = |(name, role): &(&str, FolderRole)| (name.to_string(), *role);
        expected.iter().map(owned).collect()
    }

    #[test]
    fn test_assign_declared_role_wins_over_name_in_any_language() {
        let role = |role| Some(Declared::Role(role));
        assert_eq!(
            assigned(
                "/",
                &[
                    ("Sent", None),
                    ("INBOX", role(FolderRole::All)),
                    ("Gesendet", role(FolderRole::Sent)),
                    ("Alt/Gesendet", role(FolderRole::Sent)),
                ]
            ),
            pairs(&[
                ("Sent", FolderRole::Custom),
                ("INBOX", FolderRole::Inbox),
                ("Gesendet", FolderRole::Sent),
                ("Alt/Gesendet", FolderRole::Custom),
            ])
        );
    }

    #[test]
    fn test_assign_without_declared_roles_uses_the_last_part_of_the_name() {
        assert_eq!(
            assigned(
                ".",
                &[
                    ("inbox", None),
                    ("INBOX.Old.Trash", None),
                    ("INBOX.Sent Items", None),
                    ("INBOX.Trash", None),
                    ("INBOX.Project.Archive", None),
                ]
            ),
            pairs(&[
                ("inbox", FolderRole::Inbox),
                ("INBOX.Old.Trash", FolderRole::Custom),
                ("INBOX.Sent Items", FolderRole::Sent),
                ("INBOX.Trash", FolderRole::Trash),
                ("INBOX.Project.Archive", FolderRole::Archive),
            ])
        );
        assert_eq!(
            assigned("", &[("a/Sent", None), ("Sent", None)]),
            pairs(&[("a/Sent", FolderRole::Custom), ("Sent", FolderRole::Sent)])
        );
    }

    #[test]
    fn test_assign_leaves_out_views_only_when_one_folder_has_all_mail() {
        let starred = ("Starred", Some(Declared::View));
        let all = ("All", Some(Declared::Role(FolderRole::All)));
        assert_eq!(
            assigned("/", &[starred]),
            pairs(&[("Starred", FolderRole::Custom)])
        );
        assert_eq!(
            assigned("/", &[starred, all]),
            pairs(&[("All", FolderRole::All)])
        );
    }

    #[test]
    fn test_declared_knows_the_view_of_important_mail() {
        let important = [
            NameAttribute::Marked,
            NameAttribute::Extension("\\important".into()),
        ];
        assert_eq!(declared(&important), Some(Declared::View));
        assert_eq!(declared(&[NameAttribute::Marked]), None);
    }

    #[test]
    fn test_assign_no_folders_returns_empty() {
        assert!(assign(Vec::new()).is_empty());
    }
}
