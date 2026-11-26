//! 硬件 H.264 编码的平台无关部分：编码器接口、尺寸变化时的重建，以及工厂函数。
//! 具体的平台实现放在 `win_encoder`（Windows Media Foundation）；其他平台暂无实现，
//! 工厂函数返回错误，调用方回退到 libwebrtc 自带的编码路径。

use crate::video_convert::{bgra_to_nv12, even_dimension};

pub struct EncodedChunk {
    /// Annex B 格式的 H.264 码流；关键帧前带有 SPS/PPS。
    pub data: Vec<u8>,
    pub key_frame: bool,
}

pub trait H264Encoder: Send {
    fn name(&self) -> &str;
    /// 输入一帧 NV12 数据，返回此刻已经编出的码流（异步硬件编码器可能晚一帧输出，也可能一次返回多帧）。
    fn encode(&mut self, nv12: &[u8], force_key_frame: bool) -> Result<Vec<EncodedChunk>, String>;
    fn set_bitrate(&mut self, bits_per_second: u32) -> Result<(), String>;
}

pub type EncoderFactory =
    Box<dyn Fn(u32, u32, u32, u32) -> Result<Box<dyn H264Encoder>, String> + Send>;

/// 创建当前平台的硬件 H.264 编码器（宽、高、帧率、码率）。
pub fn create_hardware_encoder(
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<Box<dyn H264Encoder>, String> {
    #[cfg(target_os = "windows")]
    {
        crate::win_encoder::MfEncoder::new(width, height, fps, bitrate)
            .map(|encoder| Box::new(encoder) as Box<dyn H264Encoder>)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height, fps, bitrate);
        Err("当前平台没有可用的硬件 H.264 编码器".to_string())
    }
}

/// 采集线程使用的编码流水线：负责 BGRA→NV12、按帧尺寸（含切换显示器后的变化）重建编码器、
/// 转发关键帧请求和码率更新。
pub struct HardwarePipeline {
    factory: EncoderFactory,
    fps: u32,
    bitrate: u32,
    encoder: Option<(Box<dyn H264Encoder>, u32, u32)>,
    nv12: Vec<u8>,
}

impl HardwarePipeline {
    pub fn new(factory: EncoderFactory, fps: u32, bitrate: u32) -> Self {
        Self {
            factory,
            fps,
            bitrate,
            encoder: None,
            nv12: Vec::new(),
        }
    }

    pub fn set_bitrate(&mut self, bits_per_second: u32) {
        self.bitrate = bits_per_second;
        if let Some((encoder, _, _)) = self.encoder.as_mut() {
            // 个别编码器不支持运行中调整码率；忽略错误，沿用原码率继续编码。
            let _ = encoder.set_bitrate(bits_per_second);
        }
    }

    #[cfg(test)]
    pub fn encoder_name(&self) -> Option<&str> {
        self.encoder.as_ref().map(|(encoder, _, _)| encoder.name())
    }

    /// 编码一帧。返回（码流列表，编码尺寸）。尺寸变化时先重建编码器，新编码器的第一帧强制为关键帧。
    pub fn encode(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        force_key_frame: bool,
    ) -> Result<(Vec<EncodedChunk>, u32, u32), String> {
        let (out_width, out_height) = (even_dimension(width), even_dimension(height));
        let mut force_key_frame = force_key_frame;
        let needs_new = self
            .encoder
            .as_ref()
            .is_none_or(|(_, w, h)| *w != out_width || *h != out_height);
        if needs_new {
            self.encoder = None;
            let encoder = (self.factory)(out_width, out_height, self.fps, self.bitrate)?;
            self.encoder = Some((encoder, out_width, out_height));
            force_key_frame = true;
        }
        bgra_to_nv12(bgra, width, height, out_width, out_height, &mut self.nv12)?;
        let (encoder, _, _) = self
            .encoder
            .as_mut()
            .ok_or_else(|| "硬件编码器不可用".to_string())?;
        let chunks = encoder.encode(&self.nv12, force_key_frame)?;
        Ok((chunks, out_width, out_height))
    }
}

/// 探测：用一个临时编码器编码若干帧纯色画面，确认硬件编码器确实能产出带关键帧的码流。
/// 成功时返回编码器名称。
pub fn probe_hardware_encoder(
    factory: &EncoderFactory,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<String, String> {
    let (width, height) = (even_dimension(width), even_dimension(height));
    let mut encoder = factory(width, height, fps, bitrate)?;
    let name = encoder.name().to_string();
    let frame_len = (width * height * 3 / 2) as usize;
    let gray = vec![128_u8; frame_len];
    let mut produced_key_frame = false;
    for index in 0..12 {
        for chunk in encoder.encode(&gray, index == 0)? {
            produced_key_frame |= chunk.key_frame;
        }
        if produced_key_frame {
            return Ok(name);
        }
    }
    Err(format!("硬件编码器「{name}」在探测帧中没有输出关键帧"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Log {
        created: Vec<(u32, u32)>,
        forced: Vec<bool>,
        bitrates: Vec<u32>,
    }

    struct Mock {
        log: Arc<Mutex<Log>>,
    }

    impl H264Encoder for Mock {
        fn name(&self) -> &str {
            "mock"
        }
        fn encode(&mut self, nv12: &[u8], force_key_frame: bool) -> Result<Vec<EncodedChunk>, String> {
            assert!(!nv12.is_empty());
            self.log.lock().unwrap().forced.push(force_key_frame);
            Ok(vec![EncodedChunk {
                data: vec![0, 0, 0, 1, 0x65],
                key_frame: force_key_frame,
            }])
        }
        fn set_bitrate(&mut self, bits_per_second: u32) -> Result<(), String> {
            self.log.lock().unwrap().bitrates.push(bits_per_second);
            Ok(())
        }
    }

    fn mock_factory(log: &Arc<Mutex<Log>>) -> EncoderFactory {
        let log = Arc::clone(log);
        Box::new(move |w, h, _, _| {
            log.lock().unwrap().created.push((w, h));
            Ok(Box::new(Mock { log: Arc::clone(&log) }))
        })
    }

    fn frame(width: u32, height: u32) -> Vec<u8> {
        vec![200; (width * height * 4) as usize]
    }

    #[test]
    fn pipeline_recreates_encoder_when_frame_size_changes_and_forces_key_frame() {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut pipeline = HardwarePipeline::new(mock_factory(&log), 30, 4_000_000);
        let (chunks, w, h) = pipeline.encode(&frame(64, 48), 64, 48, false).unwrap();
        assert_eq!((w, h), (64, 48));
        assert!(chunks[0].key_frame, "第一帧必须是关键帧");
        let (chunks, _, _) = pipeline.encode(&frame(64, 48), 64, 48, false).unwrap();
        assert!(!chunks[0].key_frame);
        let (chunks, _, _) = pipeline.encode(&frame(64, 48), 64, 48, true).unwrap();
        assert!(chunks[0].key_frame, "关键帧请求要透传给编码器");
        // 切换到另一块不同分辨率的显示器。
        let (chunks, w, h) = pipeline.encode(&frame(80, 60), 80, 60, false).unwrap();
        assert_eq!((w, h), (80, 60));
        assert!(chunks[0].key_frame);
        assert_eq!(log.lock().unwrap().created, vec![(64, 48), (80, 60)]);
    }

    #[test]
    fn pipeline_crops_odd_sizes_to_even_and_forwards_bitrate() {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut pipeline = HardwarePipeline::new(mock_factory(&log), 30, 4_000_000);
        let (_, w, h) = pipeline.encode(&frame(65, 49), 65, 49, false).unwrap();
        assert_eq!((w, h), (64, 48));
        pipeline.set_bitrate(2_000_000);
        assert_eq!(log.lock().unwrap().bitrates, vec![2_000_000]);
        assert_eq!(pipeline.encoder_name(), Some("mock"));
    }

    #[test]
    fn probe_succeeds_once_a_key_frame_appears_and_reports_failures() {
        let log = Arc::new(Mutex::new(Log::default()));
        assert_eq!(
            probe_hardware_encoder(&mock_factory(&log), 64, 48, 30, 1_000_000).unwrap(),
            "mock"
        );
        let failing: EncoderFactory = Box::new(|_, _, _, _| Err("没有设备".to_string()));
        assert_eq!(
            probe_hardware_encoder(&failing, 64, 48, 30, 1_000_000).unwrap_err(),
            "没有设备"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn unsupported_platforms_report_no_hardware_encoder() {
        assert!(create_hardware_encoder(64, 48, 30, 1_000_000).is_err());
    }
}
