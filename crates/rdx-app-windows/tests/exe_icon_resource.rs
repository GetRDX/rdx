// The generator the build scripts share (`assets/icon/ico_to_res.rs`) turns the real RDX
// icon into a resource file the MSVC linker accepts. It runs on any host and checks the
// resource bytes only, not what the linker makes of them.

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/icon/ico_to_res.rs"
));

const RT_ICON_TYPE: u16 = 3;
const RT_GROUP_ICON_TYPE: u16 = 14;
const HEADER_LEN: usize = 32;

struct Resource {
    kind: u16,
    id: u16,
    flags: u16,
    language: u16,
    data: Vec<u8>,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize
}

/// Reads a `.res` back as the linker's cvtres does: header, data, DWORD padding.
fn parse(res: &[u8]) -> Vec<Resource> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < res.len() {
        assert_eq!(at % 4, 0, "resource starts off a DWORD boundary");
        let data_len = u32_at(res, at);
        assert_eq!(u32_at(res, at + 4), HEADER_LEN, "numeric type and name");
        assert_eq!(u16_at(res, at + 8), 0xFFFF);
        assert_eq!(u16_at(res, at + 12), 0xFFFF);
        let data_at = at + HEADER_LEN;
        found.push(Resource {
            kind: u16_at(res, at + 10),
            id: u16_at(res, at + 14),
            flags: u16_at(res, at + 20),
            language: u16_at(res, at + 22),
            data: res[data_at..data_at + data_len].to_vec(),
        });
        at = (data_at + data_len + 3) & !3;
    }
    assert_eq!(at, res.len(), "file ends on a resource boundary");
    found
}

#[test]
fn real_icon_becomes_one_group_over_every_image() {
    let ico = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/icon/rdx.ico"
    ))
    .expect("the RDX icon is in the repository");
    let images = usize::from(u16_at(&ico, 4));
    let resources = parse(&ico_to_res(&ico).expect("the real icon converts"));

    assert_eq!((resources[0].kind, resources[0].id), (0, 0), "empty entry");
    assert!(resources[0].data.is_empty());
    assert!(resources[1..]
        .iter()
        .all(|resource| resource.language == 0x0409));
    assert_eq!(resources.len(), images + 2);

    let group = resources.last().expect("a group");
    assert_eq!((group.kind, group.id), (RT_GROUP_ICON_TYPE, 1));
    assert_eq!(group.flags, 0x1030);
    assert_eq!(group.data.len(), 6 + 14 * images);
    assert_eq!(usize::from(u16_at(&group.data, 4)), images);

    for index in 0..images {
        let entry = 6 + index * 16;
        let image_at = u32_at(&ico, entry + 12);
        let image = &ico[image_at..image_at + u32_at(&ico, entry + 8)];
        let group_entry = &group.data[6 + index * 14..][..14];
        let icon = &resources[index + 1];
        assert_eq!((icon.kind, icon.flags), (RT_ICON_TYPE, 0x1010));
        assert_eq!(icon.data, image, "image {index} is carried unchanged");
        assert_eq!(
            u16_at(group_entry, 12),
            icon.id,
            "group entry names its image"
        );
        assert_eq!(
            group_entry[..12],
            ico[entry..entry + 12],
            "dimensions and depth"
        );
    }
}

#[test]
fn a_file_that_is_not_an_icon_is_refused() {
    assert!(ico_to_res(b"not an icon").is_err());
}
