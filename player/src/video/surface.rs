// SPDX-License-Identifier: MPL-2.0
use crate::Failure;
use cros_codecs::{
    DecodedFormat, Fourcc, Resolution,
    libva::{
        self, Display, ExternalBufferDescriptor, Image, MemoryType, Surface, UsageHint,
        VADRMPRIMESurfaceDescriptor,
    },
    video_frame::VideoFrame,
};
use std::{rc::Rc, sync::Arc};
/// A picture in memory of the graphics driver, described so that others can use it too.
#[derive(Debug)]
pub struct Storage {
    pub files: Vec<(std::os::fd::OwnedFd, u32, u64)>,
    four: u32,
    pub drm: Vec<u32>,
    pub size: Resolution,
    pub planes: Vec<(u32, u32, u32)>,
    pub ten: bool,
}
#[derive(Debug)]
pub struct Picture(pub Arc<Storage>);
impl std::ops::Deref for Picture {
    type Target = Storage;
    fn deref(&self) -> &Storage {
        &self.0
    }
}
pub struct Shared(VADRMPRIMESurfaceDescriptor);
impl ExternalBufferDescriptor for Shared {
    type DescriptorAttribute = VADRMPRIMESurfaceDescriptor;
    const MEMORY_TYPE: MemoryType = MemoryType::DrmPrime2;
    fn va_surface_attribute(&mut self) -> VADRMPRIMESurfaceDescriptor {
        self.0
    }
}
impl VideoFrame for Picture {
    type MemDescriptor = Shared;
    type NativeHandle = Surface<Shared>;
    fn fourcc(&self) -> Fourcc {
        Fourcc::from(self.four)
    }
    fn resolution(&self) -> Resolution {
        self.size.clone()
    }
    fn get_plane_size(&self) -> Vec<usize> {
        let h = self.size.height as usize;
        vec![
            self.planes[0].2 as usize * h,
            self.planes[1].2 as usize * h.div_ceil(2),
        ]
    }
    fn get_plane_pitch(&self) -> Vec<usize> {
        self.planes.iter().map(|p| p.2 as usize).collect()
    }
    fn map<'a>(
        &'a self,
    ) -> Result<Box<dyn cros_codecs::video_frame::ReadMapping<'a> + 'a>, String> {
        Err("not mapped".into())
    }
    fn map_mut<'a>(
        &'a mut self,
    ) -> Result<Box<dyn cros_codecs::video_frame::WriteMapping<'a> + 'a>, String> {
        Err("not mapped".into())
    }
    fn to_native_handle(&self, display: &Rc<Display>) -> Result<Surface<Shared>, String> {
        use std::os::fd::AsRawFd;
        let mut d = VADRMPRIMESurfaceDescriptor {
            fourcc: self.four,
            width: self.size.width,
            height: self.size.height,
            num_objects: self.files.len() as u32,
            num_layers: self.planes.len() as u32,
            ..Default::default()
        };
        for (o, f) in d.objects.iter_mut().zip(&self.files) {
            o.fd = f.0.as_raw_fd();
            o.size = f.1;
            o.drm_format_modifier = f.2
        }
        for ((l, p), &drm) in d.layers.iter_mut().zip(&self.planes).zip(&self.drm) {
            l.drm_format = drm;
            l.num_planes = 1;
            l.object_index[0] = p.0;
            l.offset[0] = p.1;
            l.pitch[0] = p.2
        }
        let rt = if self.ten {
            libva::VA_RT_FORMAT_YUV420_10
        } else {
            libva::VA_RT_FORMAT_YUV420
        };
        display
            .create_surfaces(
                rt,
                Some(self.four),
                self.size.width,
                self.size.height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![Shared(d)],
            )
            .map_err(|e| e.to_string())?
            .pop()
            .ok_or_else(|| "no surface".into())
    }
    fn is_compressed(&self) -> bool {
        false
    }
    fn is_contiguous(&self) -> bool {
        self.files.len() == 1
    }
    // The library has no name for 10 bits in 16. It only compares the kind of subsampling.
    fn decoded_format(&self) -> Result<DecodedFormat, String> {
        Ok(DecodedFormat::NV12)
    }
    fn num_planes(&self) -> usize {
        2
    }
    fn get_horizontal_subsampling(&self) -> Vec<usize> {
        vec![1, 2]
    }
    fn get_vertical_subsampling(&self) -> Vec<usize> {
        vec![1, 2]
    }
    fn get_bytes_per_element(&self) -> Vec<usize> {
        if self.ten { vec![2, 4] } else { vec![1, 2] }
    }
    fn validate_frame(&self) -> Result<(), String> {
        Ok(())
    }
}
fn allocate(display: &Rc<Display>, size: Resolution, ten: bool) -> Result<Storage, Failure> {
    let (rt, four) = if ten {
        (libva::VA_RT_FORMAT_YUV420_10, libva::VA_FOURCC_P010)
    } else {
        (libva::VA_RT_FORMAT_YUV420, libva::VA_FOURCC_NV12)
    };
    let s = display
        .create_surfaces(
            rt,
            Some(four),
            size.width,
            size.height,
            Some(UsageHint::USAGE_HINT_DECODER | UsageHint::USAGE_HINT_EXPORT),
            vec![()],
        )
        .map_err(|_| Failure::Read)?
        .pop()
        .ok_or(Failure::Read)?;
    let e = s.export_prime().map_err(|_| Failure::Read)?;
    let planes: Vec<_> = e
        .layers
        .iter()
        .flat_map(|l| {
            (0..l.num_planes as usize).map(|p| (l.object_index[p] as u32, l.offset[p], l.pitch[p]))
        })
        .collect();
    let drm = if ten {
        vec![u32::from_le_bytes(*b"R16 "), u32::from_le_bytes(*b"GR32")]
    } else {
        vec![u32::from_le_bytes(*b"R8  "), u32::from_le_bytes(*b"GR88")]
    };
    if planes.len() != 2 || planes.iter().any(|p| p.0 as usize >= e.objects.len()) {
        return Err(Failure::Read);
    }
    let files = e
        .objects
        .into_iter()
        .map(|o| (o.fd, o.size, o.drm_format_modifier))
        .collect();
    Ok(Storage {
        files,
        four,
        drm,
        size,
        planes,
        ten,
    })
}

// The codec and the window each retain a reference until they finish with a
// surface. Keeping the descriptor accessible lets EGL import it just once.
#[derive(Default)]
pub struct Pool(Vec<Arc<Storage>>);
impl Pool {
    pub fn resize(
        &mut self,
        display: &Rc<Display>,
        info: &cros_codecs::decoder::StreamInfo,
        ten: bool,
    ) -> crate::Result<()> {
        self.0.clear();
        for _ in 0..info.min_num_frames + 7 {
            self.0.push(Arc::new(allocate(
                display,
                info.coded_resolution.clone(),
                ten,
            )?));
        }
        Ok(())
    }
    pub fn take(&self) -> Option<Picture> {
        self.0
            .iter()
            .find(|s| Arc::strong_count(s) == 1)
            .map(|s| Picture(s.clone()))
    }
}

impl Picture {
    pub fn checksum(&self, display: &Rc<Display>, size: &Resolution) -> crate::Result<u64> {
        let surface = self.to_native_handle(display).map_err(|_| Failure::Read)?;
        surface.sync().map_err(|_| Failure::Read)?;
        let format = display
            .query_image_formats()
            .map_err(|_| Failure::Read)?
            .into_iter()
            .find(|f| f.fourcc == self.four)
            .ok_or(Failure::Read)?;
        let coded = (self.size.width, self.size.height);
        let image =
            Image::create_from(&surface, format, coded, coded).map_err(|_| Failure::Read)?;
        let view = image.image();
        let bytes: &[u8] = image.as_ref();
        let width = size.width as usize * if self.ten { 2 } else { 1 };
        let mut hash = 0xcbf29ce484222325u64;
        for (plane, rows) in [size.height, size.height.div_ceil(2)]
            .into_iter()
            .enumerate()
        {
            for y in 0..rows as usize {
                let offset = view.offsets[plane] as usize + y * view.pitches[plane] as usize;
                for byte in bytes.get(offset..offset + width).ok_or(Failure::Read)? {
                    hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
                }
            }
        }
        Ok(hash)
    }
}
