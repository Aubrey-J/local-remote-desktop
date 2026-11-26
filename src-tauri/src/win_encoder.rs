//! Windows 硬件 H.264 编码：通过 Media Foundation 的硬件 MFT（NVIDIA NVENC、AMD AMF、
//! Intel Quick Sync 都以 MFT 形式暴露）把 NV12 帧编码为 Annex B 码流。
//!
//! 硬件 MFT 是异步的（事件驱动）：先等 `METransformNeedInput` 再送入帧，
//! 有 `METransformHaveOutput` 时取出码流。若编码器是同步 MFT，则按 ProcessInput /
//! ProcessOutput 的常规顺序处理。任何一步失败都返回错误，由调用方回退到软件编码。

use std::{
    mem::ManuallyDrop,
    ptr,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Media::MediaFoundation::*,
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
            Variant::VARIANT,
        },
    },
    core::{Interface, GUID, PWSTR},
};

use crate::{
    hw_encoder::{EncodedChunk, H264Encoder},
    video_convert::has_nal_type,
};

const EVENT_WAIT_TIMEOUT: Duration = Duration::from_millis(250);
const OUTPUT_WAIT_TIMEOUT: Duration = Duration::from_millis(60);
const NAL_SPS: u8 = 7;
const NAL_IDR: u8 = 5;

pub struct MfEncoder {
    name: String,
    transform: ManuallyDrop<IMFTransform>,
    events: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    /// 异步编码器已通知“可以送入”的次数 / 已通知“有输出”的次数。
    need_input: usize,
    have_output: usize,
    provides_samples: bool,
    output_buffer_size: u32,
    sequence_header: Vec<u8>,
    frame_duration_100ns: i64,
    frame_index: i64,
    com_initialized: bool,
}

// MFT 对象由创建它的线程（采集线程）独占使用；MTA 下的 COM 对象本身可跨线程。
unsafe impl Send for MfEncoder {}

fn describe<T>(what: &str, result: windows::core::Result<T>) -> Result<T, String> {
    result.map_err(|error| format!("{what}失败：{error}"))
}

fn variant_u32(value: u32) -> VARIANT {
    VARIANT::from(value)
}

fn pack_u32_pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

impl MfEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        unsafe {
            // 若线程已按其他模式初始化过（RPC_E_CHANGED_MODE），沿用现有模式，不计入我们的初始化。
            let com_initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            match Self::create(width, height, fps, bitrate, com_initialized) {
                Ok(encoder) => Ok(encoder),
                Err(error) => {
                    if com_initialized {
                        CoUninitialize();
                    }
                    Err(error)
                }
            }
        }
    }

    unsafe fn create(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        com_initialized: bool,
    ) -> Result<Self, String> {
        unsafe {
            describe("初始化 Media Foundation", MFStartup(MF_VERSION, MFSTARTUP_FULL))?;
            let (transform, name) = match Self::activate_hardware_transform() {
                Ok(found) => found,
                Err(error) => {
                    let _ = MFShutdown();
                    return Err(error);
                }
            };
            let mut encoder = Self {
                name,
                transform: ManuallyDrop::new(transform),
                events: None,
                codec_api: None,
                need_input: 0,
                have_output: 0,
                provides_samples: false,
                output_buffer_size: 0,
                sequence_header: Vec::new(),
                frame_duration_100ns: 10_000_000 / i64::from(fps.max(1)),
                frame_index: 0,
                com_initialized,
            };
            // 之后失败时 Drop 会负责 MFShutdown / CoUninitialize。
            encoder.configure(width, height, fps, bitrate)?;
            Ok(encoder)
        }
    }

    /// 枚举硬件 H.264 编码 MFT，返回第一个能成功激活的。
    unsafe fn activate_hardware_transform() -> Result<(IMFTransform, String), String> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
            let mut count = 0_u32;
            describe(
                "枚举硬件 H.264 编码器",
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    Some(&input),
                    Some(&output),
                    &mut activates,
                    &mut count,
                ),
            )?;
            if activates.is_null() || count == 0 {
                return Err("系统中没有可用的硬件 H.264 编码器".to_string());
            }
            let list = std::slice::from_raw_parts(activates, count as usize);
            let mut found = None;
            let mut last_error = String::new();
            for activate in list.iter().flatten() {
                match activate.ActivateObject::<IMFTransform>() {
                    Ok(transform) => {
                        found = Some((transform, friendly_name(activate)));
                        break;
                    }
                    Err(error) => last_error = format!("激活硬件编码器失败：{error}"),
                }
            }
            // 释放 MFTEnumEx 分配的数组（元素的引用计数随 Option<IMFActivate> 的 Drop 释放）。
            for index in 0..count as usize {
                ptr::drop_in_place(activates.add(index));
            }
            CoTaskMemFree(Some(activates as *const _));
            found.ok_or_else(|| {
                if last_error.is_empty() {
                    "没有可激活的硬件 H.264 编码器".to_string()
                } else {
                    last_error
                }
            })
        }
    }

    unsafe fn configure(&mut self, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<(), String> {
        unsafe {
            if let Ok(attributes) = self.transform.GetAttributes() {
                if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                    describe(
                        "解锁异步编码器",
                        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1),
                    )?;
                    self.events = Some(describe("获取编码器事件接口", self.transform.cast::<IMFMediaEventGenerator>())?);
                }
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            // 编码参数先于媒体类型设置；不支持的项目静默跳过（不同厂商支持范围不同）。
            self.codec_api = self.transform.cast::<ICodecAPI>().ok();
            self.set_codec(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
            self.set_codec(
                &CODECAPI_AVEncCommonRateControlMode,
                variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            self.set_codec(&CODECAPI_AVEncCommonMeanBitRate, variant_u32(bitrate));
            // 关键帧只在请求时产生，避免周期性关键帧造成的码率尖峰。
            self.set_codec(&CODECAPI_AVEncMPVGOPSize, variant_u32(fps.max(1) * 60));
            self.set_codec(&CODECAPI_AVEncMPVDefaultBPictureCount, variant_u32(0));

            let output_type = describe("创建输出类型", MFCreateMediaType())?;
            describe("设置输出类型", output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video))?;
            describe("设置输出类型", output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))?;
            describe("设置码率", output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate))?;
            describe("设置分辨率", output_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height)))?;
            describe("设置帧率", output_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1)))?;
            describe("设置像素宽高比", output_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1)))?;
            describe(
                "设置扫描方式",
                output_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32),
            )?;
            // Constrained Baseline：无 B 帧，解码兼容性最好。
            describe(
                "设置编码档次",
                output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32),
            )?;
            describe("应用输出类型", self.transform.SetOutputType(0, &output_type, 0))?;

            let input_type = describe("创建输入类型", MFCreateMediaType())?;
            describe("设置输入类型", input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video))?;
            describe("设置输入类型", input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))?;
            describe("设置分辨率", input_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height)))?;
            describe("设置帧率", input_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1)))?;
            describe("设置像素宽高比", input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1)))?;
            describe(
                "设置扫描方式",
                input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32),
            )?;
            // 与 video_convert 的 BT.709 有限范围转换保持一致，让解码端还原正确的颜色。
            let _ = input_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = input_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = input_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            describe("应用输入类型", self.transform.SetInputType(0, &input_type, 0))?;

            let info = describe("读取输出流信息", self.transform.GetOutputStreamInfo(0))?;
            self.provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            self.output_buffer_size = info.cbSize.max(width * height);

            if let Ok(current) = self.transform.GetOutputCurrentType(0) {
                if let Ok(size) = current.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    let mut header = vec![0_u8; size as usize];
                    if current
                        .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)
                        .is_ok()
                    {
                        self.sequence_header = header;
                    }
                }
            }

            describe(
                "启动编码器",
                self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0),
            )?;
            describe(
                "启动编码器",
                self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0),
            )?;
            describe(
                "启动编码器",
                self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0),
            )?;
            Ok(())
        }
    }

    fn set_codec(&self, api: &GUID, value: VARIANT) {
        if let Some(codec) = &self.codec_api {
            // 某些厂商不支持个别属性；忽略即可，编码器会使用默认值。
            let _ = unsafe { codec.SetValue(api, &value) };
        }
    }

    /// 异步模式下读取尚未处理的事件，累计“可送入 / 有输出”的次数。
    unsafe fn drain_events(&mut self) -> Result<(), String> {
        let Some(events) = self.events.clone() else {
            return Ok(());
        };
        loop {
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => match unsafe { event.GetType() } {
                    Ok(kind) if kind == METransformNeedInput.0 as u32 => self.need_input += 1,
                    Ok(kind) if kind == METransformHaveOutput.0 as u32 => self.have_output += 1,
                    _ => {}
                },
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(error) => return Err(format!("读取编码器事件失败：{error}")),
            }
        }
    }

    unsafe fn wait_until(
        &mut self,
        timeout: Duration,
        mut done: impl FnMut(&Self) -> bool,
    ) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            unsafe { self.drain_events()? };
            if done(self) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    unsafe fn make_input_sample(&mut self, nv12: &[u8]) -> Result<IMFSample, String> {
        unsafe {
            let buffer = describe("分配输入缓冲区", MFCreateMemoryBuffer(nv12.len() as u32))?;
            let mut data: *mut u8 = ptr::null_mut();
            describe("锁定输入缓冲区", buffer.Lock(&mut data, None, None))?;
            ptr::copy_nonoverlapping(nv12.as_ptr(), data, nv12.len());
            describe("解锁输入缓冲区", buffer.Unlock())?;
            describe("设置输入长度", buffer.SetCurrentLength(nv12.len() as u32))?;
            let sample = describe("创建输入样本", MFCreateSample())?;
            describe("添加输入缓冲区", sample.AddBuffer(&buffer))?;
            describe(
                "设置时间戳",
                sample.SetSampleTime(self.frame_index * self.frame_duration_100ns),
            )?;
            describe("设置帧时长", sample.SetSampleDuration(self.frame_duration_100ns))?;
            self.frame_index += 1;
            Ok(sample)
        }
    }

    /// 取出一个输出样本；没有可用输出时返回 `None`。
    unsafe fn pull_output(&mut self) -> Result<Option<EncodedChunk>, String> {
        unsafe {
            let provided = if self.provides_samples {
                None
            } else {
                let buffer = describe("分配输出缓冲区", MFCreateMemoryBuffer(self.output_buffer_size))?;
                let sample = describe("创建输出样本", MFCreateSample())?;
                describe("添加输出缓冲区", sample.AddBuffer(&buffer))?;
                Some(sample)
            };
            let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0_u32;
            let result = self.transform.ProcessOutput(0, &mut outputs, &mut status);
            let sample = ManuallyDrop::take(&mut outputs[0].pSample);
            let _events = ManuallyDrop::take(&mut outputs[0].pEvents);
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(error) => return Err(format!("读取编码输出失败：{error}")),
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            let buffer = describe("合并输出缓冲区", sample.ConvertToContiguousBuffer())?;
            let mut data: *mut u8 = ptr::null_mut();
            let mut length = 0_u32;
            describe("锁定输出缓冲区", buffer.Lock(&mut data, None, Some(&mut length)))?;
            let mut bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
            describe("解锁输出缓冲区", buffer.Unlock())?;
            if bytes.is_empty() {
                return Ok(None);
            }
            let key_frame = has_nal_type(&bytes, NAL_IDR)
                || sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
            // 个别编码器的关键帧不带参数集；缺失时补上，保证接收端能从任意关键帧开始解码。
            if key_frame && !has_nal_type(&bytes, NAL_SPS) && !self.sequence_header.is_empty() {
                let mut with_header = self.sequence_header.clone();
                with_header.extend_from_slice(&bytes);
                bytes = with_header;
            }
            Ok(Some(EncodedChunk { data: bytes, key_frame }))
        }
    }
}

unsafe fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut value = PWSTR::null();
        let mut length = 0_u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut value, &mut length)
            .is_ok()
            && !value.is_null()
        {
            let name = value.to_string().unwrap_or_default();
            CoTaskMemFree(Some(value.0 as *const _));
            if !name.is_empty() {
                return name;
            }
        }
        "硬件 H.264 编码器".to_string()
    }
}

impl H264Encoder for MfEncoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn encode(&mut self, nv12: &[u8], force_key_frame: bool) -> Result<Vec<EncodedChunk>, String> {
        unsafe {
            if force_key_frame {
                self.set_codec(&CODECAPI_AVEncVideoForceKeyFrame, variant_u32(1));
            }
            let sample = self.make_input_sample(nv12)?;
            let mut chunks = Vec::new();

            if self.events.is_some() {
                // 异步 MFT：等到它声明可以接收输入再送入，否则 ProcessInput 会返回 NOTACCEPTING。
                if !self.wait_until(EVENT_WAIT_TIMEOUT, |encoder| encoder.need_input > 0)? {
                    return Err("硬件编码器长时间没有请求输入".to_string());
                }
                describe("送入视频帧", self.transform.ProcessInput(0, &sample, 0))?;
                self.need_input -= 1;
                self.wait_until(OUTPUT_WAIT_TIMEOUT, |encoder| encoder.have_output > 0)?;
                while self.have_output > 0 {
                    self.have_output -= 1;
                    if let Some(chunk) = self.pull_output()? {
                        chunks.push(chunk);
                    }
                }
            } else {
                describe("送入视频帧", self.transform.ProcessInput(0, &sample, 0))?;
                while let Some(chunk) = self.pull_output()? {
                    chunks.push(chunk);
                }
            }
            Ok(chunks)
        }
    }

    fn set_bitrate(&mut self, bits_per_second: u32) -> Result<(), String> {
        let codec = self
            .codec_api
            .as_ref()
            .ok_or_else(|| "编码器不支持动态调整码率".to_string())?;
        unsafe {
            codec
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bits_per_second))
                .map_err(|error| format!("调整编码码率失败：{error}"))
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // 必须先释放所有 COM 对象，再关闭 Media Foundation。
            drop(self.events.take());
            drop(self.codec_api.take());
            ManuallyDrop::drop(&mut self.transform);
            let _ = MFShutdown();
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}
