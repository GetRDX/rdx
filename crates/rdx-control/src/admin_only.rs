//! Which folders and files a sign-in task with administrator rights may run from: only those
//! that nothing but administrators can change. A task at the highest run level runs its program
//! elevated, without a prompt, so a program a standard process of the account could replace would
//! hand that process administrator rights. The rule here reads an object's owner and access list
//! as Windows reports them and fails closed: an access list it does not understand is refused.

/// Who an owner or an access entry names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trustee {
    Administrators,
    System,
    /// `NT SERVICE\TrustedInstaller`, which owns `Program Files` itself.
    TrustedInstaller,
    /// Anyone else, the account itself and every group it is in among them.
    Other,
}

impl Trustee {
    fn is_administrative(self) -> bool {
        !matches!(self, Trustee::Other)
    }
}

/// One entry of an access list, as far as the rule needs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ace {
    Allowed {
        trustee: Trustee,
        mask: u32,
        /// The entry only passes to children and does not apply to this object.
        inherit_only: bool,
    },
    /// A deny entry only takes rights away.
    Denied,
    /// An entry type the rule does not read (object, callback, conditional).
    Unknown,
}

const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// `FILE_WRITE_DATA` (a folder: add a file).
const WRITE_DATA: u32 = 0x0002;
/// `FILE_APPEND_DATA` (a folder: add a subfolder).
const APPEND_DATA: u32 = 0x0004;
const WRITE_EA: u32 = 0x0010;
const DELETE_CHILD: u32 = 0x0040;
const WRITE_ATTRIBUTES: u32 = 0x0100;

/// Every right that changes an object, its name or what it holds, or who may do so.
const CHANGES: u32 = DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_ALL
    | GENERIC_WRITE
    | WRITE_DATA
    | APPEND_DATA
    | WRITE_EA
    | DELETE_CHILD
    | WRITE_ATTRIBUTES;

/// The rights over a folder's entries, over the folder itself (deleting or renaming it moves
/// everything it holds), or over who may change them.
const REPLACES_CHILDREN: u32 = DELETE | DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_ALL;

/// Whether only administrators can change an object: it is owned by Administrators, SYSTEM or
/// TrustedInstaller (an owner can always rewrite the access list), it has an access list (none
/// grants everyone everything), and every entry that applies to it and grants a change names one
/// of them. An entry of an unknown type refuses the object.
pub fn is_admin_only(owner: Trustee, dacl: Option<&[Ace]>) -> bool {
    let Some(dacl) = dacl else {
        return false;
    };
    owner.is_administrative()
        && dacl.iter().all(|ace| match *ace {
            Ace::Allowed {
                trustee,
                mask,
                inherit_only,
            } => inherit_only || mask & CHANGES == 0 || trustee.is_administrative(),
            Ace::Denied => true,
            Ace::Unknown => false,
        })
}

/// Whether a folder above the administrator-only ones keeps its entries: an administrator owns
/// it and nobody else may delete or rename what it holds, or take the rights to. A drive's root
/// lets every user add folders to it, which replaces nothing that is there.
pub fn keeps_children(owner: Trustee, dacl: Option<&[Ace]>) -> bool {
    let Some(dacl) = dacl else {
        return false;
    };
    owner.is_administrative()
        && dacl.iter().all(|ace| match *ace {
            Ace::Allowed {
                trustee,
                mask,
                inherit_only,
            } => inherit_only || mask & REPLACES_CHILDREN == 0 || trustee.is_administrative(),
            Ace::Denied => true,
            Ace::Unknown => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_EXECUTE: u32 = 0x0012_00a9;
    const FULL: u32 = 0x001f_01ff;
    const MODIFY: u32 = 0x0013_01bf;

    fn allow(trustee: Trustee, mask: u32) -> Ace {
        Ace::Allowed {
            trustee,
            mask,
            inherit_only: false,
        }
    }

    /// The folder RDX makes, and `Program Files` as Windows ships it, pass; the account may
    /// read and run what they hold.
    #[test]
    fn folders_only_administrators_can_change_are_accepted() {
        let rdx = [
            allow(Trustee::System, FULL),
            allow(Trustee::Administrators, FULL),
            allow(Trustee::Other, READ_EXECUTE),
        ];
        assert!(is_admin_only(Trustee::Administrators, Some(&rdx)));
        let program_files = [
            allow(Trustee::TrustedInstaller, FULL),
            allow(Trustee::System, MODIFY),
            allow(Trustee::Administrators, MODIFY),
            allow(Trustee::Other, READ_EXECUTE),
            // CREATOR OWNER: passes to what is made inside, applies to nothing here.
            Ace::Allowed {
                trustee: Trustee::Other,
                mask: GENERIC_ALL,
                inherit_only: true,
            },
            Ace::Denied,
        ];
        assert!(is_admin_only(
            Trustee::TrustedInstaller,
            Some(&program_files)
        ));
    }

    /// Each way a standard process could change the object or its entries refuses it, and so
    /// does an owner that is not an administrator, a missing access list and an entry the rule
    /// cannot read.
    #[test]
    fn anything_a_standard_process_could_change_is_refused() {
        let base = [
            allow(Trustee::System, FULL),
            allow(Trustee::Administrators, FULL),
        ];
        for right in [
            DELETE,
            WRITE_DAC,
            WRITE_OWNER,
            GENERIC_ALL,
            GENERIC_WRITE,
            WRITE_DATA,
            APPEND_DATA,
            WRITE_EA,
            DELETE_CHILD,
            WRITE_ATTRIBUTES,
        ] {
            let mut dacl = base.to_vec();
            dacl.push(allow(Trustee::Other, READ_EXECUTE | right));
            assert!(
                !is_admin_only(Trustee::Administrators, Some(&dacl)),
                "{right:#x}"
            );
        }
        assert!(
            !is_admin_only(Trustee::Other, Some(&base)),
            "owned by the account"
        );
        assert!(
            !is_admin_only(Trustee::Administrators, None),
            "no access list"
        );
        let mut unknown = base.to_vec();
        unknown.push(Ace::Unknown);
        assert!(!is_admin_only(Trustee::Administrators, Some(&unknown)));
    }

    /// A drive's root lets users add folders but not remove or rename one, and passes; one that
    /// lets them delete or rename it or what it holds, or rewrite its access list, does not.
    #[test]
    fn a_folder_above_keeps_its_entries_only_while_users_cannot_remove_them() {
        let root = [
            allow(Trustee::Administrators, FULL),
            allow(Trustee::System, FULL),
            allow(Trustee::Other, READ_EXECUTE),
            allow(Trustee::Other, APPEND_DATA),
            Ace::Allowed {
                trustee: Trustee::Other,
                mask: MODIFY,
                inherit_only: true,
            },
        ];
        assert!(keeps_children(Trustee::TrustedInstaller, Some(&root)));
        for right in [DELETE, DELETE_CHILD, WRITE_DAC, WRITE_OWNER, GENERIC_ALL] {
            let mut dacl = root.to_vec();
            dacl.push(allow(Trustee::Other, right));
            assert!(!keeps_children(Trustee::System, Some(&dacl)), "{right:#x}");
        }
        assert!(
            !keeps_children(Trustee::Other, Some(&root)),
            "owned by the account"
        );
        assert!(!keeps_children(Trustee::System, None));
        assert!(!keeps_children(Trustee::System, Some(&[Ace::Unknown])));
    }
}
