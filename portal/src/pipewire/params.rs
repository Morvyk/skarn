//! The params a stream negotiates with: what it offers, what it needs once a format is fixed,
//! and how to read the format a consumer chose.
//!
//! A stream connects with one `EnumFormat` per layout it can deliver, the preferred first: raw
//! video of exactly the capture's buffer size, a variable frame rate (`framerate` 0/1) and a
//! `maxFramerate` from 1 up to the source's refresh. The consumer picks one and PipeWire hands it
//! back as the `Format`; the stream then asks for its buffers (`Buffers`: shm memfds of
//! `width × 4`-byte rows, which the portal allocates itself) and the metadata it fills in every
//! buffer (`Meta`: the header with the timestamp, the damage, the transform).
//!
//! Pods are built as [`Object`]s and serialised to bytes, which must outlive the call that
//! hands them to PipeWire ([`pods`]).

use std::io::Cursor;
use std::mem::size_of;

use ::pipewire::spa;
use spa::param::video::VideoInfoRaw;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::sys;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

use super::formats::{self, PixelFormat};
use crate::capture::shm::BYTES_PER_PIXEL;

/// How many buffers a stream asks for: one in Skarn's hands (a capture waits there until the
/// source changes), one with the consumer, and one to spare, at least two and at most eight.
pub const BUFFERS: (i32, i32, i32) = (3, 2, 8);

/// The most damage rectangles a buffer carries; more are merged into the last one.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// What a stream offers: the layouts, the preferred first, of one size, at up to a rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub formats: Vec<&'static PixelFormat>,
    /// Width and height in pixels: the capture's buffer size.
    pub size: (u32, u32),
    /// The highest `maxFramerate` a consumer may choose, and the default.
    pub max_fps: u32,
}

impl Offer {
    /// One `EnumFormat` per layout, serialised.
    pub fn enum_formats(&self) -> Vec<Vec<u8>> {
        self.formats
            .iter()
            .map(|format| serialize(&enum_format(format, self.size, self.max_fps)))
            .collect()
    }
}

/// What a consumer chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub format: &'static PixelFormat,
    /// Width and height in pixels.
    pub size: (u32, u32),
    /// The `maxFramerate` it fixed, rounded up to whole frames a second; `None` if it fixed none.
    pub max_fps: Option<u32>,
}

impl Negotiated {
    /// Bytes per row of a buffer.
    pub fn stride(&self) -> u32 {
        self.size.0 * BYTES_PER_PIXEL
    }

    /// Bytes of a whole buffer.
    pub fn data_len(&self) -> u32 {
        self.stride() * self.size.1
    }
}

fn property(key: u32, value: Value) -> Property {
    Property::new(key, value)
}

fn id(value: u32) -> Value {
    Value::Id(Id(value))
}

/// The `EnumFormat` of `format` in buffers of `size`, at up to `max_fps` frames a second.
pub fn enum_format(format: &PixelFormat, (width, height): (u32, u32), max_fps: u32) -> Object {
    let max_fps = max_fps.max(1);
    Object {
        type_: sys::SPA_TYPE_OBJECT_Format,
        id: sys::SPA_PARAM_EnumFormat,
        properties: vec![
            property(sys::SPA_FORMAT_mediaType, id(sys::SPA_MEDIA_TYPE_video)),
            property(sys::SPA_FORMAT_mediaSubtype, id(sys::SPA_MEDIA_SUBTYPE_raw)),
            property(sys::SPA_FORMAT_VIDEO_format, id(format.video.as_raw())),
            property(
                sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle { width, height }),
            ),
            // Frames come when the source changes: a variable rate.
            property(
                sys::SPA_FORMAT_VIDEO_framerate,
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_maxFramerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: max_fps, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: max_fps, denom: 1 },
                    },
                ))),
            ),
        ],
    }
}

/// The `Buffers` param for memfds holding `negotiated`'s frames: one block of `width × 4`-byte
/// rows each.
pub fn shm_buffers(negotiated: &Negotiated) -> Object {
    let (default, min, max) = BUFFERS;
    let int = |value: u32| Value::Int(i32::try_from(value).unwrap_or(i32::MAX));
    Object {
        type_: sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: sys::SPA_PARAM_Buffers,
        properties: vec![
            property(
                sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default, min, max },
                ))),
            ),
            property(sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            property(sys::SPA_PARAM_BUFFERS_size, int(negotiated.data_len())),
            property(sys::SPA_PARAM_BUFFERS_stride, int(negotiated.stride())),
            property(sys::SPA_PARAM_BUFFERS_align, Value::Int(16)),
            property(
                sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: 1 << sys::SPA_DATA_MemFd,
                        flags: Vec::new(),
                    },
                ))),
            ),
        ],
    }
}

/// A `Meta` param for metadata of `type_`, `size` bytes (or a range of sizes).
fn meta(type_: u32, size: Value) -> Object {
    Object {
        type_: sys::SPA_TYPE_OBJECT_ParamMeta,
        id: sys::SPA_PARAM_Meta,
        properties: vec![
            property(sys::SPA_PARAM_META_type, id(type_)),
            property(sys::SPA_PARAM_META_size, size),
        ],
    }
}

fn int_size<T>(count: usize) -> i32 {
    (size_of::<T>() * count) as i32
}

/// The metadata every buffer carries: the header (timestamp and sequence number), up to
/// [`MAX_DAMAGE_RECTS`] damage rectangles (at least one), and the transform.
pub fn metas() -> [Object; 3] {
    let region = int_size::<sys::spa_meta_region>;
    [
        meta(sys::SPA_META_Header, Value::Int(int_size::<sys::spa_meta_header>(1))),
        meta(
            sys::SPA_META_VideoDamage,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: region(MAX_DAMAGE_RECTS),
                    min: region(1),
                    max: region(MAX_DAMAGE_RECTS),
                },
            ))),
        ),
        meta(
            sys::SPA_META_VideoTransform,
            Value::Int(int_size::<sys::spa_meta_videotransform>(1)),
        ),
    ]
}

/// The params a stream sets once `negotiated` is fixed: its buffers, then its metadata.
pub fn after_format(negotiated: &Negotiated) -> Vec<Vec<u8>> {
    let mut params = vec![serialize(&shm_buffers(negotiated))];
    params.extend(metas().iter().map(serialize));
    params
}

/// Reads the `Format` a consumer chose. Fails for a layout the portal did not offer (or cannot
/// capture into through shm) or an empty size.
pub fn parse_format(pod: &Pod) -> Result<Negotiated, String> {
    let mut info = VideoInfoRaw::new();
    info.parse(pod)
        .map_err(|err| format!("the format is not raw video: {err}"))?;
    let format = formats::by_video(info.format())
        .filter(|format| format.shm_capable())
        .ok_or_else(|| format!("the format is {:?}, which the portal does not offer", info.format()))?;
    let size = info.size();
    if size.width == 0 || size.height == 0 {
        return Err(format!("the format has the size {}x{}", size.width, size.height));
    }
    let rate = info.max_framerate();
    let max_fps = (rate.num > 0 && rate.denom > 0).then(|| rate.num.div_ceil(rate.denom));
    Ok(Negotiated {
        format,
        size: (size.width, size.height),
        max_fps,
    })
}

/// `object` as the bytes of a pod.
pub fn serialize(object: &Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object.clone()))
        .expect("pods of plain values serialise")
        .0
        .into_inner()
}

/// Serialised params as the pods PipeWire takes.
pub fn pods(params: &[Vec<u8>]) -> Vec<&Pod> {
    params
        .iter()
        .map(|bytes| Pod::from_bytes(bytes).expect("serialised pods parse"))
        .collect()
}

#[cfg(test)]
mod tests {
    use spa::param::video::VideoFormat;
    use spa::pod::PodPropFlags;
    use spa::pod::deserialize::PodDeserializer;

    use super::*;
    use crate::pipewire::formats::FORMATS;

    /// Parses `bytes` back into a value.
    fn parse(bytes: &[u8]) -> Object {
        match PodDeserializer::deserialize_any_from(bytes).expect("a pod").1 {
            Value::Object(object) => object,
            other => panic!("not an object: {other:?}"),
        }
    }

    /// The value of property `key` of the serialised object `bytes`, found as PipeWire finds it,
    /// with its flags.
    fn find(bytes: &[u8], key: u32) -> Option<(PodPropFlags, Value)> {
        let pod = Pod::from_bytes(bytes).expect("a pod");
        let flags = pod.as_object().expect("an object").find_prop(Id(key))?.flags();
        let property = parse(bytes)
            .properties
            .into_iter()
            .find(|property| property.key == key)?;
        Some((flags, property.value))
    }

    fn bgrx() -> &'static PixelFormat {
        formats::by_video(VideoFormat::BGRx).unwrap()
    }

    #[test]
    fn enum_formats_offer_one_layout_each_at_the_capture_size() {
        let offer = Offer {
            formats: vec![bgrx(), formats::by_video(VideoFormat::RGBA).unwrap()],
            size: (1920, 1080),
            max_fps: 144,
        };
        let pods = offer.enum_formats();
        assert_eq!(pods.len(), 2);
        let object = parse(&pods[0]);
        assert_eq!(
            (object.type_, object.id),
            (sys::SPA_TYPE_OBJECT_Format, sys::SPA_PARAM_EnumFormat)
        );
        assert_eq!(
            object,
            enum_format(bgrx(), (1920, 1080), 144),
            "survives the round trip"
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_mediaType),
            Some((PodPropFlags::empty(), id(sys::SPA_MEDIA_TYPE_video)))
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_mediaSubtype),
            Some((PodPropFlags::empty(), id(sys::SPA_MEDIA_SUBTYPE_raw)))
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_format).unwrap().1,
            id(sys::SPA_VIDEO_FORMAT_BGRx)
        );
        assert_eq!(
            find(&pods[1], sys::SPA_FORMAT_VIDEO_format).unwrap().1,
            id(sys::SPA_VIDEO_FORMAT_RGBA)
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_size).unwrap().1,
            Value::Rectangle(Rectangle {
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_framerate).unwrap().1,
            Value::Fraction(Fraction { num: 0, denom: 1 }),
            "a variable rate"
        );
        let Some((_, Value::Choice(ChoiceValue::Fraction(Choice(_, range))))) =
            find(&pods[0], sys::SPA_FORMAT_VIDEO_maxFramerate)
        else {
            panic!("maxFramerate is not a choice of fractions");
        };
        assert_eq!(
            range,
            ChoiceEnum::Range {
                default: Fraction { num: 144, denom: 1 },
                min: Fraction { num: 1, denom: 1 },
                max: Fraction { num: 144, denom: 1 },
            }
        );
        // Neither a shm format nor a modifier is anything a consumer must not fixate.
        assert_eq!(find(&pods[0], sys::SPA_FORMAT_VIDEO_modifier), None);
        // At least one frame a second.
        assert_eq!(enum_format(bgrx(), (8, 8), 0), enum_format(bgrx(), (8, 8), 1));
    }

    #[test]
    fn shm_buffers_are_memfds_of_whole_frames() {
        let negotiated = Negotiated {
            format: bgrx(),
            size: (1920, 1080),
            max_fps: Some(60),
        };
        assert_eq!((negotiated.stride(), negotiated.data_len()), (7680, 7680 * 1080));
        let bytes = serialize(&shm_buffers(&negotiated));
        let object = parse(&bytes);
        assert_eq!(
            (object.type_, object.id),
            (sys::SPA_TYPE_OBJECT_ParamBuffers, sys::SPA_PARAM_Buffers)
        );
        let value = |key| find(&bytes, key).unwrap().1;
        assert_eq!(
            value(sys::SPA_PARAM_BUFFERS_buffers),
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 3,
                    min: 2,
                    max: 8
                }
            )))
        );
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_blocks), Value::Int(1));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_size), Value::Int(7680 * 1080));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_stride), Value::Int(7680));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_align), Value::Int(16));
        let Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, flags }))) =
            value(sys::SPA_PARAM_BUFFERS_dataType)
        else {
            panic!("dataType is not a choice of flags");
        };
        assert_eq!(default, 1 << sys::SPA_DATA_MemFd, "memfds only");
        assert!(flags.is_empty());
    }

    #[test]
    fn metas_are_the_header_damage_and_transform() {
        let metas: Vec<Vec<u8>> = metas().iter().map(serialize).collect();
        let types: Vec<Value> = metas
            .iter()
            .map(|bytes| find(bytes, sys::SPA_PARAM_META_type).unwrap().1)
            .collect();
        assert_eq!(
            types,
            [
                sys::SPA_META_Header,
                sys::SPA_META_VideoDamage,
                sys::SPA_META_VideoTransform
            ]
            .map(id)
        );
        for bytes in &metas {
            let object = parse(bytes);
            assert_eq!(
                (object.type_, object.id),
                (sys::SPA_TYPE_OBJECT_ParamMeta, sys::SPA_PARAM_Meta)
            );
        }
        assert_eq!(find(&metas[0], sys::SPA_PARAM_META_size).unwrap().1, Value::Int(32));
        assert_eq!(
            find(&metas[1], sys::SPA_PARAM_META_size).unwrap().1,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 16 * 16,
                    min: 16,
                    max: 16 * 16
                }
            ))),
            "16-byte regions, up to 16"
        );
        assert_eq!(find(&metas[2], sys::SPA_PARAM_META_size).unwrap().1, Value::Int(4));

        let negotiated = Negotiated {
            format: bgrx(),
            size: (4, 4),
            max_fps: None,
        };
        let after = after_format(&negotiated);
        assert_eq!(after.len(), 4);
        assert_eq!(parse(&after[0]).id, sys::SPA_PARAM_Buffers, "the buffers first");
        assert_eq!(pods(&after).len(), 4);
    }

    /// The fixed format a consumer sends back, as PipeWire's own pod builder would.
    fn chosen(video: u32, size: (u32, u32), max: Option<Fraction>) -> Vec<u8> {
        let mut properties = vec![
            property(sys::SPA_FORMAT_mediaType, id(sys::SPA_MEDIA_TYPE_video)),
            property(sys::SPA_FORMAT_mediaSubtype, id(sys::SPA_MEDIA_SUBTYPE_raw)),
            property(sys::SPA_FORMAT_VIDEO_format, id(video)),
            property(
                sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle {
                    width: size.0,
                    height: size.1,
                }),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_framerate,
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
        ];
        if let Some(max) = max {
            properties.push(property(sys::SPA_FORMAT_VIDEO_maxFramerate, Value::Fraction(max)));
        }
        serialize(&Object {
            type_: sys::SPA_TYPE_OBJECT_Format,
            id: sys::SPA_PARAM_Format,
            properties,
        })
    }

    #[test]
    fn a_chosen_format_is_read_back() {
        let pod = chosen(
            sys::SPA_VIDEO_FORMAT_BGRA,
            (640, 480),
            Some(Fraction { num: 60, denom: 1 }),
        );
        let negotiated = parse_format(Pod::from_bytes(&pod).unwrap()).unwrap();
        assert_eq!(negotiated.format.video, VideoFormat::BGRA);
        assert_eq!((negotiated.size, negotiated.max_fps), ((640, 480), Some(60)));

        // 30000/1001 is just under 30: rounded up, so the pace never falls below it.
        let pod = chosen(
            sys::SPA_VIDEO_FORMAT_RGBx,
            (8, 2),
            Some(Fraction {
                num: 30000,
                denom: 1001,
            }),
        );
        let negotiated = parse_format(Pod::from_bytes(&pod).unwrap()).unwrap();
        assert_eq!(negotiated.format.video, VideoFormat::RGBx);
        assert_eq!(negotiated.max_fps, Some(30));

        let pod = chosen(sys::SPA_VIDEO_FORMAT_BGRx, (8, 2), None);
        assert_eq!(parse_format(Pod::from_bytes(&pod).unwrap()).unwrap().max_fps, None);
    }

    #[test]
    fn formats_the_portal_did_not_offer_are_refused() {
        let pod = chosen(sys::SPA_VIDEO_FORMAT_I420, (8, 8), None);
        let err = parse_format(Pod::from_bytes(&pod).unwrap()).unwrap_err();
        assert!(err.contains("does not offer"), "{err}");
        // 10-bit layouts never travel through shm.
        let pod = chosen(sys::SPA_VIDEO_FORMAT_xRGB_210LE, (8, 8), None);
        assert!(parse_format(Pod::from_bytes(&pod).unwrap()).is_err());
        let pod = chosen(sys::SPA_VIDEO_FORMAT_BGRx, (0, 8), None);
        assert!(
            parse_format(Pod::from_bytes(&pod).unwrap())
                .unwrap_err()
                .contains("0x8")
        );
        // Every 8-bit layout of the table is accepted.
        for format in FORMATS.iter().filter(|format| format.shm_capable()) {
            let pod = chosen(format.video.as_raw(), (8, 8), None);
            assert_eq!(parse_format(Pod::from_bytes(&pod).unwrap()).unwrap().format, format);
        }
    }
}
