use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_shell::ShellExt;
use walkdir::WalkDir;

use std::sync::Arc;

use crate::hw::{
    self, append_video_encode_args, run_ffmpeg_with_fallback_progress, HwAccelMode,
};
use crate::logger;
use crate::naming::{build_output_name, join_output_path, ratio_output_name};
use crate::process::{
    crop_image_region_ex, crop_video_region_encoded, probe_video_codec,
    process_image, process_video_with_progress,
    video_codec_is_hevc, VideoRegionEncode,
};
use crate::types::{
    CustomCropOptions, FileInfo, JoinOptions, NamingOptions, ProcessOptions, ProcessProgress,
    RatioImageOutput, RatioOutputOptions, RatioVideoOutput, VideoMergeOptions, IMAGE_EXTENSIONS,
    VIDEO_EXTENSIONS,
};

fn get_file_type(path: &PathBuf) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        Some("image".to_string())
    } else if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        Some("video".to_string())
    } else {
        None
    }
}

pub(crate) fn emit_progress(
    app: &AppHandle,
    event: &str,
    current: usize,
    total: usize,
    current_file: &str,
    status: &str,
    file_pct: f64,
) {
    let total_f = total.max(1) as f64;
    let done = (current.saturating_sub(1)) as f64;
    let pct = ((done + (file_pct / 100.0).clamp(0.0, 1.0)) / total_f * 100.0).clamp(0.0, 100.0);
    let progress = ProcessProgress {
        current,
        total,
        current_file: current_file.to_string(),
        status: status.to_string(),
        percent: pct,
    };
    let _ = app.emit(event, &progress);
}

fn generate_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}", now.as_millis())
}

fn default_naming() -> NamingOptions {
    NamingOptions::default()
}

fn even_dim(v: u32) -> u32 {
    (v & !1u32).max(2)
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalize_image_ext(ext: &str) -> String {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "gif" => {
            ext.trim().trim_start_matches('.').to_ascii_lowercase()
        }
        _ => "jpg".to_string(),
    }
}

pub(crate) fn normalize_video_ext(ext: &str) -> String {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "mp4" | "m4v" | "avi" | "mov" | "mkv" | "wmv" | "flv" | "webm" => {
            ext.trim().trim_start_matches('.').to_ascii_lowercase()
        }
        _ => "mp4".to_string(),
    }
}

pub(crate) fn build_ratio_video_encode(opts: Option<&RatioVideoOutput>, source_codec: &str) -> VideoRegionEncode {
    let Some(v) = opts else {
        return VideoRegionEncode::legacy();
    };
    let codec = if v.convert_h265_to_h264 || !video_codec_is_hevc(source_codec) {
        "h264"
    } else {
        "hevc"
    };
    let (profile, level) = if v.set_level {
        (non_empty(&v.target_profile), non_empty(&v.target_level))
    } else {
        (None, None)
    };
    let quality = if v.compress {
        Some(v.compress_quality.clamp(1, 100))
    } else {
        // 未开压缩时沿用原先裁剪的质量，避免结果突然变差
        Some(80)
    };
    let (scale_width, scale_height) =
        if v.resize && v.target_width > 0 && v.target_height > 0 {
            (even_dim(v.target_width), even_dim(v.target_height))
        } else {
            (0, 0)
        };
    VideoRegionEncode {
        codec: codec.to_string(),
        quality,
        bitrate: if v.reduce_bitrate {
            non_empty(&v.target_bitrate)
        } else {
            None
        },
        profile,
        level,
        mute: v.mute,
        scale_width,
        scale_height,
        framerate: if v.change_framerate && v.target_framerate > 0.0 {
            v.target_framerate
        } else {
            0.0
        },
    }
}

fn ratio_image_adjust(opts: Option<&RatioImageOutput>) -> (Option<u32>, u32, u32) {
    let Some(image) = opts else {
        return (None, 0, 0);
    };
    let quality = if image.compress {
        Some(image.compress_quality.clamp(1, 100))
    } else {
        None
    };
    let (resize_w, resize_h) = if image.resize && image.target_width > 0 && image.target_height > 0
    {
        (image.target_width, image.target_height)
    } else {
        (0, 0)
    };
    (quality, resize_w, resize_h)
}

/// 把 -100～100 的偏移映射到多余边距上的起点。0 为居中，且与旧的整数除法居中一致。
fn offset_origin(slack: u32, percent: f64) -> u32 {
    if slack == 0 {
        return 0;
    }
    let pct = if percent.is_finite() {
        percent.clamp(-100.0, 100.0)
    } else {
        0.0
    };
    if pct == 0.0 {
        return slack / 2;
    }
    let half = slack as f64 / 2.0;
    let origin = (half + half * (pct / 100.0)).round();
    if origin <= 0.0 {
        0
    } else {
        (origin as u32).min(slack)
    }
}

pub(crate) fn compute_cover_crop(
    width: u32,
    height: u32,
    target_ratio: f64,
    offset_x_pct: f64,
    offset_y_pct: f64,
) -> (u32, u32, u32, u32) {
    let video_ratio = width as f64 / height as f64;
    let (mut crop_w, mut crop_h, mut crop_x, mut crop_y) = if target_ratio < video_ratio {
        let ch = height;
        let cw = ((height as f64 * target_ratio) as u32).clamp(1, width);
        let slack = width.saturating_sub(cw);
        let cx = offset_origin(slack, offset_x_pct);
        (cw, ch, cx, 0u32)
    } else {
        let cw = width;
        let ch = ((width as f64 / target_ratio) as u32).clamp(1, height);
        let slack = height.saturating_sub(ch);
        let cy = offset_origin(slack, offset_y_pct);
        (cw, ch, 0u32, cy)
    };
    crop_w = even_dim(crop_w);
    crop_h = even_dim(crop_h);
    crop_x = crop_x & !1u32;
    crop_y = crop_y & !1u32;
    if crop_x + crop_w > width {
        crop_x = even_dim(width.saturating_sub(crop_w)) & !1u32;
    }
    if crop_y + crop_h > height {
        crop_y = even_dim(height.saturating_sub(crop_h)) & !1u32;
    }
    (crop_w, crop_h, crop_x, crop_y)
}

#[tauri::command]
pub fn get_input_dir(app: AppHandle) -> Result<String, String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let input_dir = app_dir.join("input");
    std::fs::create_dir_all(&input_dir).map_err(|e| e.to_string())?;
    Ok(input_dir.to_string_lossy().to_string())
}

#[tauri::command]
pub fn get_output_dir(app: AppHandle) -> Result<String, String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let output_dir = app_dir.join("output");
    std::fs::create_dir_all(&output_dir).map_err(|e| e.to_string())?;
    Ok(output_dir.to_string_lossy().to_string())
}

#[tauri::command]
pub fn set_custom_dirs(app: AppHandle, input_path: String, output_path: String) -> Result<(), String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let config_path = app_dir.join("config.json");

    let mut config = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).unwrap_or_default();
        serde_json::from_str(&content).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    config["input_dir"] = serde_json::json!(input_path);
    config["output_dir"] = serde_json::json!(output_path);

    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub fn get_custom_dirs(app: AppHandle) -> Result<(String, String), String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let config_path = app_dir.join("config.json");

    if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
        let config: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        let input = config["input_dir"].as_str().unwrap_or("").to_string();
        let output = config["output_dir"].as_str().unwrap_or("").to_string();
        if !input.is_empty() && !output.is_empty() {
            return Ok((input, output));
        }
    }

    let input_dir = app_dir.join("input");
    let output_dir = app_dir.join("output");
    std::fs::create_dir_all(&input_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&output_dir).map_err(|e| e.to_string())?;
    Ok((
        input_dir.to_string_lossy().to_string(),
        output_dir.to_string_lossy().to_string(),
    ))
}

#[tauri::command]
pub fn set_naming_options(app: AppHandle, naming: NamingOptions) -> Result<(), String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let config_path = app_dir.join("config.json");

    let mut config = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).unwrap_or_default();
        serde_json::from_str(&content).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    config["naming"] = serde_json::to_value(&naming).map_err(|e| e.to_string())?;
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn get_naming_options(app: AppHandle) -> Result<NamingOptions, String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let config_path = app_dir.join("config.json");

    if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
        let config: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        if let Some(naming) = config.get("naming") {
            if let Ok(opts) = serde_json::from_value::<NamingOptions>(naming.clone()) {
                return Ok(opts);
            }
        }
    }
    Ok(default_naming())
}

fn read_config_json(app: &AppHandle) -> Result<(PathBuf, serde_json::Value), String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let config_path = app_dir.join("config.json");
    let config = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).unwrap_or_default();
        serde_json::from_str(&content).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    Ok((config_path, config))
}

fn load_hw_accel_preference(app: &AppHandle) {
    if let Ok((_, config)) = read_config_json(app) {
        if let Some(mode) = config.get("hw_accel_mode").and_then(|v| v.as_str()) {
            hw::set_preference(HwAccelMode::from_config(mode));
        }
    }
}

#[derive(serde::Serialize)]
pub struct HwAccelOptions {
    pub mode: String,
    pub active_h264: String,
    pub active_hevc: String,
    pub encoders: Vec<hw::HwEncoderInfo>,
}

#[tauri::command]
pub async fn get_hw_accel_options(app: AppHandle) -> Result<HwAccelOptions, String> {
    load_hw_accel_preference(&app);
    let _ = hw::ensure_detected(&app, false).await;
    Ok(HwAccelOptions {
        mode: hw::get_preference().as_config(),
        active_h264: hw::resolve_encoder("h264"),
        active_hevc: hw::resolve_encoder("hevc"),
        encoders: hw::list_encoder_infos(),
    })
}

#[tauri::command]
pub fn set_hw_accel_mode(app: AppHandle, mode: String) -> Result<(), String> {
    let parsed = HwAccelMode::from_config(&mode);
    hw::set_preference(parsed.clone());
    let (config_path, mut config) = read_config_json(&app)?;
    config["hw_accel_mode"] = serde_json::json!(parsed.as_config());
    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn detect_hw_encoders(app: AppHandle) -> Result<HwAccelOptions, String> {
    load_hw_accel_preference(&app);
    hw::ensure_detected(&app, true).await?;
    Ok(HwAccelOptions {
        mode: hw::get_preference().as_config(),
        active_h264: hw::resolve_encoder("h264"),
        active_hevc: hw::resolve_encoder("hevc"),
        encoders: hw::list_encoder_infos(),
    })
}

#[tauri::command]
pub fn scan_input_files(input_dir: String) -> Result<Vec<FileInfo>, String> {
    let mut files = Vec::new();
    let path = PathBuf::from(&input_dir);

    if !path.exists() {
        return Err("输入目录不存在".to_string());
    }

    for entry in WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path().to_path_buf();
        if path.is_file() {
            if let Some(file_type) = get_file_type(&path) {
                let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                files.push(FileInfo {
                    path: path.to_string_lossy().to_string(),
                    name: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                    file_type,
                    size_bytes,
                });
            }
        }
    }

    Ok(files)
}

#[tauri::command]
pub async fn get_video_dimensions(app: AppHandle, video_path: String) -> Result<(u32, u32), String> {
    let output = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| format!("无法找到FFprobe: {}", e))?
        .args(&[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            &video_path,
        ])
        .output()
        .await
        .map_err(|e| format!("无法执行FFprobe: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFprobe执行失败: {}", stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = stdout.trim().split(',').collect();

    if parts.len() >= 2 {
        let width = parts[0].parse::<u32>().map_err(|_| "无法解析视频宽度")?;
        let height = parts[1].parse::<u32>().map_err(|_| "无法解析视频高度")?;
        Ok((width, height))
    } else {
        Err("无法获取视频尺寸".to_string())
    }
}

/// 原片视频流信息，供前端在「降码率 / Profile-Level / 帧率」旁展示原片对应值
#[derive(Debug, Clone, serde::Serialize)]
pub struct VideoStreamInfo {
    pub width: u32,
    pub height: u32,
    /// 编码名，如 h264 / hevc
    pub codec: String,
    /// profile，如 High / Main / Constrained Baseline
    pub profile: String,
    /// level，如 4.0 / 5.1
    pub level: String,
    /// 视频流码率（bps），取不到为 None
    pub bitrate: Option<u64>,
    /// 帧率，取不到为 None
    pub framerate: Option<f64>,
}

/// ffprobe 的 level 是整数：H.264 为 40 → 4.0，HEVC 为 120 → 4.0 / 153 → 5.1
fn format_stream_level(codec: &str, level: i64) -> String {
    if level <= 0 {
        return String::new();
    }
    if codec == "hevc" || codec == "h265" {
        let major = level / 30;
        let sub = match level % 30 {
            0 => 0,
            3 => 1,
            6 => 2,
            _ => 0,
        };
        return format!("{major}.{sub}");
    }
    format!("{}.{}", level / 10, level % 10)
}

/// 解析 ffprobe 的 "30000/1001" 形式帧率
fn parse_frame_rate(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "0/0" {
        return None;
    }
    let value = match raw.split_once('/') {
        Some((num, den)) => {
            let num: f64 = num.trim().parse().ok()?;
            let den: f64 = den.trim().parse().ok()?;
            if den == 0.0 {
                return None;
            }
            num / den
        }
        None => raw.parse().ok()?,
    };
    if value.is_finite() && value > 0.0 {
        Some(value)
    } else {
        None
    }
}

#[tauri::command]
pub async fn get_video_stream_info(
    app: AppHandle,
    video_path: String,
) -> Result<VideoStreamInfo, String> {
    let output = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| format!("无法找到FFprobe: {}", e))?
        .args(&[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,codec_name,profile,level,bit_rate,r_frame_rate,avg_frame_rate:format=bit_rate",
            "-of",
            "json",
            &video_path,
        ])
        .output()
        .await
        .map_err(|e| format!("无法执行FFprobe: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFprobe执行失败: {}", stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|_| "无法解析FFprobe输出".to_string())?;

    let stream = json
        .get("streams")
        .and_then(|s| s.get(0))
        .ok_or_else(|| "未找到视频流".to_string())?;

    let width = stream
        .get("width")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "无法解析视频宽度".to_string())? as u32;
    let height = stream
        .get("height")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "无法解析视频高度".to_string())? as u32;

    let codec = stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let profile = stream
        .get("profile")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let level = stream
        .get("level")
        .and_then(|v| v.as_i64())
        .map(|l| format_stream_level(&codec, l))
        .unwrap_or_default();

    // 码率优先取视频流，缺失时退回容器总码率
    let bitrate = stream
        .get("bit_rate")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|b| *b > 0)
        .or_else(|| {
            json.get("format")
                .and_then(|f| f.get("bit_rate"))
                .and_then(|v| v.as_str())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|b| *b > 0)
        });

    let framerate = stream
        .get("avg_frame_rate")
        .and_then(|v| v.as_str())
        .and_then(parse_frame_rate)
        .or_else(|| {
            stream
                .get("r_frame_rate")
                .and_then(|v| v.as_str())
                .and_then(parse_frame_rate)
        });

    Ok(VideoStreamInfo {
        width,
        height,
        codec,
        profile,
        level,
        bitrate,
        framerate,
    })
}

#[tauri::command]
pub async fn get_image_dimensions(app: AppHandle, image_path: String) -> Result<(u32, u32), String> {
    let output = app
        .shell()
        .sidecar("magick")
        .map_err(|e| format!("无法找到ImageMagick: {}", e))?
        .args(&["identify", "-format", "%w %h", &image_path])
        .output()
        .await
        .map_err(|e| format!("无法执行ImageMagick: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("读取图片尺寸失败: {}", stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = stdout.trim().split_whitespace().collect();
    if parts.len() >= 2 {
        let width = parts[0].parse::<u32>().map_err(|_| "无法解析图片宽度")?;
        let height = parts[1].parse::<u32>().map_err(|_| "无法解析图片高度")?;
        Ok((width, height))
    } else {
        Err("无法获取图片尺寸".to_string())
    }
}

#[tauri::command]
pub async fn extract_video_frame(app: AppHandle, video_path: String) -> Result<String, String> {
    let temp_dir = std::env::temp_dir();
    let frame_path = temp_dir.join(format!("crop_preview_{}.jpg", generate_timestamp()));
    let frame_path_str = frame_path.to_string_lossy().to_string();

    let output = app
        .shell()
        .sidecar("ffmpeg")
        .map_err(|e| format!("无法找到FFmpeg: {}", e))?
        .args(&["-i", &video_path, "-vframes", "1", "-q:v", "2", "-y", &frame_path_str])
        .output()
        .await
        .map_err(|e| format!("无法执行FFmpeg: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("提取视频帧失败: {}", stderr));
    }

    let image_data = std::fs::read(&frame_path).map_err(|e| format!("读取帧图片失败: {}", e))?;
    let _ = std::fs::remove_file(&frame_path);

    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let base64_data = STANDARD.encode(&image_data);
    Ok(format!("data:image/jpeg;base64,{}", base64_data))
}

#[tauri::command]
pub async fn load_image_preview(image_path: String) -> Result<String, String> {
    let image_data = std::fs::read(&image_path).map_err(|e| format!("读取图片失败: {}", e))?;
    let ext = PathBuf::from(&image_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "image/jpeg",
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let base64_data = STANDARD.encode(&image_data);
    Ok(format!("data:{};base64,{}", mime, base64_data))
}

#[tauri::command]
pub async fn process_files(
    app: AppHandle,
    input_dir: String,
    output_dir: String,
    options: ProcessOptions,
    file_type_filter: Option<String>,
    naming: Option<NamingOptions>,
    file_paths: Option<Vec<String>>,
) -> Result<String, String> {
    logger::info(format!(
        "开始批量处理 filter={:?} paths={}",
        file_type_filter,
        file_paths.as_ref().map(|p| p.len()).unwrap_or(0)
    ));
    std::fs::create_dir_all(&output_dir).map_err(|e| e.to_string())?;

    let naming = naming.unwrap_or_else(default_naming);
    let mut files = scan_input_files(input_dir.clone())?;

    if let Some(ref filter) = file_type_filter {
        files.retain(|f| f.file_type == *filter);
    }
    if let Some(ref paths) = file_paths {
        let set: std::collections::HashSet<&str> = paths.iter().map(|s| s.as_str()).collect();
        files.retain(|f| set.contains(f.path.as_str()));
    }

    let total = files.len();
    if total == 0 {
        logger::warn("批量处理：没有选中可处理的媒体文件");
        return Err("没有选中可处理的媒体文件".to_string());
    }

    let mut success_count = 0;
    let mut error_count = 0;
    let mut errors: Vec<String> = Vec::new();

    for (index, file) in files.iter().enumerate() {
        let current = index + 1;
        emit_progress(
            &app,
            "process-progress",
            current,
            total,
            &file.name,
            "processing",
            0.0,
        );
        logger::info(format!(
            "处理 [{}/{}] {} ({})",
            current, total, file.name, file.file_type
        ));

        let force_ext = if file.file_type == "video"
            && options.convert_format
            && !options.target_format.is_empty()
        {
            Some(options.target_format.as_str())
        } else if file.file_type == "image"
            && options.convert_format
            && !options.target_format.is_empty()
        {
            Some(options.target_format.as_str())
        } else {
            None
        };

        let out_name = build_output_name(&file.name, &naming, force_ext);
        let output_path = join_output_path(&output_dir, &out_name);

        if let Some(parent) = output_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let app_for_cb = app.clone();
        let file_name = file.name.clone();
        let on_file_progress: Arc<dyn Fn(f64) + Send + Sync> = Arc::new(move |file_pct: f64| {
            emit_progress(
                &app_for_cb,
                "process-progress",
                current,
                total,
                &file_name,
                "processing",
                file_pct,
            );
        });

        let result = match file.file_type.as_str() {
            "image" => {
                let r =
                    process_image(&app, &file.path, &output_path.to_string_lossy(), &options).await;
                if r.is_ok() {
                    on_file_progress(100.0);
                }
                r
            }
            "video" => {
                process_video_with_progress(
                    &app,
                    &file.path,
                    &output_path.to_string_lossy(),
                    &options,
                    Some(on_file_progress),
                )
                .await
            }
            _ => Err("不支持的文件类型".to_string()),
        };

        match result {
            Ok(_) => {
                success_count += 1;
                logger::info(format!("成功: {} -> {}", file.name, output_path.display()));
            }
            Err(e) => {
                error_count += 1;
                let detail = format!("{}: {}", file.name, e);
                logger::error(format!("失败: {}", detail));
                errors.push(detail);
            }
        }
    }

    emit_progress(
        &app,
        "process-progress",
        total,
        total,
        "",
        "completed",
        100.0,
    );

    if error_count > 0 {
        let msg = format!(
            "处理完成: {} 成功, {} 失败\n失败详情:\n{}",
            success_count,
            error_count,
            errors.join("\n")
        );
        logger::warn(format!(
            "批量处理结束: {} 成功, {} 失败",
            success_count, error_count
        ));
        Ok(msg)
    } else {
        let msg = format!("全部处理完成: {} 个文件", success_count);
        logger::info(&msg);
        Ok(msg)
    }
}

#[tauri::command]
pub async fn crop_by_ratios(
    app: AppHandle,
    input_dir: String,
    output_dir: String,
    ratios: Vec<String>,
    file_type_filter: Option<String>,
    file_paths: Option<Vec<String>>,
    output_options: Option<RatioOutputOptions>,
) -> Result<String, String> {
    if ratios.is_empty() {
        logger::warn("比例裁剪：未添加比例");
        return Err("请至少添加一个比例".to_string());
    }

    let offset_x = output_options.as_ref().map(|o| o.offset_x).unwrap_or(0.0);
    let offset_y = output_options.as_ref().map(|o| o.offset_y).unwrap_or(0.0);
    logger::info(format!(
        "开始比例裁剪 ratios={:?} filter={:?} paths={} offset=({:.1}%, {:.1}%)",
        ratios,
        file_type_filter,
        file_paths.as_ref().map(|p| p.len()).unwrap_or(0),
        offset_x,
        offset_y
    ));
    std::fs::create_dir_all(&output_dir).map_err(|e| e.to_string())?;

    let mut files = scan_input_files(input_dir.clone())?;
    if let Some(ref filter) = file_type_filter {
        files.retain(|f| f.file_type == *filter);
    }
    if let Some(ref paths) = file_paths {
        let set: std::collections::HashSet<&str> = paths.iter().map(|s| s.as_str()).collect();
        files.retain(|f| set.contains(f.path.as_str()));
    }

    if files.is_empty() {
        logger::warn("比例裁剪：没有选中可裁剪的媒体文件");
        return Err("没有选中可裁剪的媒体文件".to_string());
    }

    let total = files.len() * ratios.len();
    let mut success_count = 0;
    let mut error_count = 0;
    let mut errors: Vec<String> = Vec::new();
    let mut current = 0;

    for file in &files {
        let (width, height) = match file.file_type.as_str() {
            "video" => match get_video_dimensions(app.clone(), file.path.clone()).await {
                Ok(d) => d,
                Err(e) => {
                    for ratio in &ratios {
                        current += 1;
                        errors.push(format!("{} ({}): {}", file.name, ratio, e));
                        error_count += 1;
                    }
                    continue;
                }
            },
            "image" => match get_image_dimensions(app.clone(), file.path.clone()).await {
                Ok(d) => d,
                Err(e) => {
                    for ratio in &ratios {
                        current += 1;
                        errors.push(format!("{} ({}): {}", file.name, ratio, e));
                        error_count += 1;
                    }
                    continue;
                }
            },
            _ => continue,
        };

        if width == 0 || height == 0 {
            for ratio in &ratios {
                current += 1;
                errors.push(format!("{} ({}): 尺寸无效", file.name, ratio));
                error_count += 1;
            }
            continue;
        }

        let file_stem = PathBuf::from(&file.name)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let orig_ext = PathBuf::from(&file.name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(if file.file_type == "video" { "mp4" } else { "jpg" })
            .to_string();

        let image_opts = output_options.as_ref().map(|o| &o.image);
        let video_opts = output_options.as_ref().map(|o| &o.video);
        let out_ext = if file.file_type == "video" {
            if video_opts.map(|v| v.convert_mp4).unwrap_or(true) {
                "mp4".to_string()
            } else {
                normalize_video_ext(&orig_ext)
            }
        } else if image_opts.map(|i| i.convert_format).unwrap_or(false) {
            normalize_image_ext(
                image_opts
                    .map(|i| i.target_format.as_str())
                    .unwrap_or("jpg"),
            )
        } else {
            orig_ext.clone()
        };
        let (image_quality, image_resize_w, image_resize_h) = ratio_image_adjust(image_opts);
        let source_codec = if file.file_type == "video" && output_options.is_some() {
            probe_video_codec(&app, &file.path).await.unwrap_or_default()
        } else {
            String::new()
        };
        let video_encode = if file.file_type == "video" {
            Some(build_ratio_video_encode(video_opts, &source_codec))
        } else {
            None
        };

        for ratio in &ratios {
            current += 1;
            let label = format!("{} ({})", file.name, ratio);
            emit_progress(
                &app,
                "crop-progress",
                current,
                total,
                &label,
                "processing",
                0.0,
            );

            let ratio_parts: Vec<&str> = ratio.split(':').collect();
            if ratio_parts.len() != 2 {
                errors.push(format!("{} ({}): 比例格式无效", file.name, ratio));
                error_count += 1;
                continue;
            }

            let rw: f64 = ratio_parts[0].parse().unwrap_or(0.0);
            let rh: f64 = ratio_parts[1].parse().unwrap_or(0.0);
            if rw <= 0.0 || rh <= 0.0 {
                errors.push(format!("{} ({}): 比例值无效", file.name, ratio));
                error_count += 1;
                continue;
            }

            let target_ratio = rw / rh;
            let (crop_w, crop_h, crop_x, crop_y) =
                compute_cover_crop(width, height, target_ratio, offset_x, offset_y);

            let output_filename = ratio_output_name(&file_stem, ratio, target_ratio, &out_ext);
            let output_path = PathBuf::from(&output_dir).join(&output_filename);

            let app_for_cb = app.clone();
            let label_cb = label.clone();
            let on_file_progress: Arc<dyn Fn(f64) + Send + Sync> =
                Arc::new(move |file_pct: f64| {
                    emit_progress(
                        &app_for_cb,
                        "crop-progress",
                        current,
                        total,
                        &label_cb,
                        "processing",
                        file_pct,
                    );
                });

            let result = match file.file_type.as_str() {
                "video" => {
                    let Some(encode) = video_encode.as_ref() else {
                        return Err("视频编码参数缺失".to_string());
                    };
                    crop_video_region_encoded(
                        &app,
                        &file.path,
                        &output_path.to_string_lossy(),
                        crop_x,
                        crop_y,
                        crop_w,
                        crop_h,
                        encode,
                        Some(on_file_progress),
                    )
                    .await
                }
                "image" => {
                    let r = crop_image_region_ex(
                        &app,
                        &file.path,
                        &output_path.to_string_lossy(),
                        crop_x,
                        crop_y,
                        crop_w,
                        crop_h,
                        image_quality,
                        image_resize_w,
                        image_resize_h,
                    )
                    .await;
                    if r.is_ok() {
                        on_file_progress(100.0);
                    }
                    r
                }
                _ => Err("不支持的文件类型".to_string()),
            };

            match result {
                Ok(_) => success_count += 1,
                Err(e) => {
                    errors.push(format!("{} ({}): {}", file.name, ratio, e));
                    error_count += 1;
                }
            }
        }
    }

    emit_progress(&app, "crop-progress", total, total, "", "completed", 100.0);

    if error_count > 0 {
        logger::warn(format!(
            "比例裁剪结束: {} 成功, {} 失败",
            success_count, error_count
        ));
        Ok(format!(
            "裁剪完成: {} 成功, {} 失败\n失败详情:\n{}",
            success_count,
            error_count,
            errors.join("\n")
        ))
    } else {
        let msg = format!("全部裁剪完成: {} 个文件", success_count);
        logger::info(&msg);
        Ok(msg)
    }
}

// 兼容旧命令名
#[tauri::command]
pub async fn crop_videos_by_ratios(
    app: AppHandle,
    input_dir: String,
    output_dir: String,
    ratios: Vec<String>,
) -> Result<String, String> {
    crop_by_ratios(
        app,
        input_dir,
        output_dir,
        ratios,
        Some("video".to_string()),
        None,
        None,
    )
    .await
}

#[tauri::command]
pub async fn get_file_thumbnail(
    app: AppHandle,
    path: String,
    file_type: String,
) -> Result<String, String> {
    // 返回磁盘缓存路径，前端用 convertFileSrc 加载（避免 base64 占内存）
    let thumb = crate::thumb_cache::get_cached_thumbnail_path(&app, &path, &file_type).await?;
    Ok(thumb.to_string_lossy().to_string())
}

#[tauri::command]
pub async fn custom_crop(app: AppHandle, options: CustomCropOptions) -> Result<String, String> {
    if options.crop_width == 0 || options.crop_height == 0 {
        logger::warn("自定义裁剪：尺寸无效");
        return Err("裁剪尺寸无效".to_string());
    }

    let input = PathBuf::from(&options.input_path);
    if !input.is_file() {
        logger::error(format!("自定义裁剪：输入不存在 {}", options.input_path));
        return Err("输入文件不存在".to_string());
    }

    logger::info(format!(
        "开始自定义裁剪 {} {}x{}+{}+{}",
        options.input_path,
        options.crop_width,
        options.crop_height,
        options.crop_x,
        options.crop_y
    ));
    std::fs::create_dir_all(&options.output_dir).map_err(|e| e.to_string())?;

    let file_name = input
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "crop_output".to_string());
    let file_type = get_file_type(&input).unwrap_or_else(|| "image".to_string());

    let force_ext = if file_type == "video" {
        let to_mp4 = options
            .video
            .as_ref()
            .map(|v| v.convert_mp4)
            .unwrap_or(true);
        if to_mp4 {
            Some("mp4".to_string())
        } else {
            None
        }
    } else if options.image.as_ref().map(|i| i.convert_format).unwrap_or(false) {
        Some(normalize_image_ext(
            options
                .image
                .as_ref()
                .map(|i| i.target_format.as_str())
                .unwrap_or("jpg"),
        ))
    } else {
        None
    };
    let out_name = build_output_name(&file_name, &options.naming, force_ext.as_deref());
    let output_path = join_output_path(&options.output_dir, &out_name);

    let file_label = file_name.clone();
    emit_progress(
        &app,
        "process-progress",
        1,
        1,
        &file_label,
        "processing",
        0.0,
    );

    let app_for_cb = app.clone();
    let label_cb = file_label.clone();
    let on_file_progress: Arc<dyn Fn(f64) + Send + Sync> = Arc::new(move |file_pct: f64| {
        emit_progress(
            &app_for_cb,
            "process-progress",
            1,
            1,
            &label_cb,
            "processing",
            file_pct,
        );
    });

    let result = match file_type.as_str() {
        "video" => {
            let source = probe_video_codec(&app, &options.input_path)
                .await
                .unwrap_or_default();
            let encode = build_ratio_video_encode(options.video.as_ref(), &source);
            crop_video_region_encoded(
                &app,
                &options.input_path,
                &output_path.to_string_lossy(),
                options.crop_x,
                options.crop_y,
                options.crop_width,
                options.crop_height,
                &encode,
                Some(on_file_progress),
            )
            .await
        }
        "image" => {
            let (quality, resize_w, resize_h) = ratio_image_adjust(options.image.as_ref());
            let r = crop_image_region_ex(
                &app,
                &options.input_path,
                &output_path.to_string_lossy(),
                options.crop_x,
                options.crop_y,
                options.crop_width,
                options.crop_height,
                quality,
                resize_w,
                resize_h,
            )
            .await;
            if r.is_ok() {
                on_file_progress(100.0);
            }
            r
        }
        _ => Err("不支持的文件类型".to_string()),
    };

    match result {
        Ok(()) => {
            emit_progress(
                &app,
                "process-progress",
                1,
                1,
                &file_label,
                "completed",
                100.0,
            );
            let msg = format!("裁剪完成: {}", output_path.to_string_lossy());
            logger::info(&msg);
            Ok(msg)
        }
        Err(e) => {
            logger::error(format!("自定义裁剪失败: {}", e));
            Err(e)
        }
    }
}

/// 规范化输出帧率：仅允许 30 / 60
fn studio_fps(video: Option<&RatioVideoOutput>, legacy: Option<u32>) -> Option<u32> {
    if let Some(v) = video {
        if v.change_framerate && v.target_framerate > 0.0 {
            let fps = v.target_framerate.round() as i32;
            if (1..=120).contains(&fps) {
                return Some(fps as u32);
            }
        }
        return None;
    }
    normalize_output_fps(legacy)
}

fn resize_pair(resize: bool, width: u32, height: u32) -> Option<(u32, u32)> {
    if resize && width > 0 && height > 0 {
        Some((even_dim(width), even_dim(height)))
    } else {
        None
    }
}

fn image_quality_args(path: &str, image: Option<&RatioImageOutput>) -> Vec<String> {
    let Some(image) = image else {
        return Vec::new();
    };
    if !image.compress {
        return Vec::new();
    }
    let ext = PathBuf::from(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "png" {
        return Vec::new();
    }
    let q = image.compress_quality.clamp(1, 100);
    let qscale = (2 + (100 - q) * 29 / 99).clamp(2, 31);
    vec!["-q:v".into(), qscale.to_string()]
}

fn normalize_output_fps(fps: Option<u32>) -> Option<u32> {
    match fps {
        Some(30) => Some(30),
        Some(60) => Some(60),
        _ => None,
    }
}

/// fps 滤镜：升帧会补帧（重复帧），降帧会丢帧
fn fps_filter_segment(fps: u32) -> String {
    format!("fps={}", fps)
}

fn validate_video_level(level: &str) -> bool {
    matches!(
        level,
        "3.0" | "3.1" | "3.2" | "4.0" | "4.1" | "4.2" | "5.0" | "5.1" | "5.2"
    )
}

fn validate_video_profile(profile: &str) -> bool {
    matches!(profile, "baseline" | "main" | "high")
}

#[tauri::command]
pub async fn merge_videos(app: AppHandle, options: VideoMergeOptions) -> Result<String, String> {
    if let Err(e) = validate_merge_options(&options) {
        logger::warn(format!("双路拼接参数无效: {}", e));
        return Err(e);
    }
    logger::info(format!(
        "开始双路拼接 kind={} layout={} -> {}",
        options.media_kind, options.layout, options.output_path
    ));

    if let Some(parent) = PathBuf::from(&options.output_path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let first = &options.slots[0];
    let second = &options.slots[1];
    let is_image = options.media_kind == "image";
    let stack_filter = if options.layout == "vertical" {
        "vstack"
    } else {
        "hstack"
    };
    let out_fps = if is_image {
        None
    } else {
        studio_fps(options.video.as_ref(), options.output_fps)
    };
    let extra_scale = if is_image {
        options.image.as_ref().and_then(|image| {
            resize_pair(image.resize, image.target_width, image.target_height)
        })
    } else {
        options.video.as_ref().and_then(|video| {
            resize_pair(video.resize, video.target_width, video.target_height)
        })
    };

    // 视频：各路先 scale，再 fps（不足 60 时补帧），再 stack
    let (s0, s1) = if let Some(fps) = out_fps {
        let f = fps_filter_segment(fps);
        (
            format!("scale={}:{},{},setsar=1", first.width, first.height, f),
            format!("scale={}:{},{},setsar=1", second.width, second.height, f),
        )
    } else {
        (
            format!("scale={}:{},setsar=1", first.width, first.height),
            format!("scale={}:{},setsar=1", second.width, second.height),
        )
    };

    let mut filter = format!(
        "[0:v]{}[v0];[1:v]{}[v1];[v0][v1]{}=inputs=2{}[v]",
        s0,
        s1,
        stack_filter,
        if is_image { "" } else { ":shortest=1" },
    );

    if let (Some(width), Some(height)) = (options.output_width, options.output_height) {
        filter.push_str(&format!(";[v]scale={}:{},setsar=1[outv]", width, height));
    } else {
        filter.push_str(";[v]setsar=1[outv]");
    }
    let map_label = if let Some((width, height)) = extra_scale {
        filter.push_str(&format!(
            ";[outv]scale={}:{},setsar=1[outv2]",
            width, height
        ));
        "[outv2]"
    } else {
        "[outv]"
    };

    let mut args: Vec<String> = vec![
        "-i".to_string(),
        first.path.clone(),
        "-i".to_string(),
        second.path.clone(),
        "-filter_complex".to_string(),
        filter,
        "-map".to_string(),
        map_label.to_string(),
    ];

    if is_image {
        args.extend(["-frames:v".to_string(), "1".to_string()]);
        args.extend(image_quality_args(
            &options.output_path,
            options.image.as_ref(),
        ));
    } else {
        let encode = if options.video.is_some() {
            let source = probe_video_codec(&app, &first.path)
                .await
                .unwrap_or_default();
            build_ratio_video_encode(options.video.as_ref(), &source)
        } else {
            let profile = if options.set_level {
                let p = options
                    .video_profile
                    .as_deref()
                    .unwrap_or("high")
                    .to_lowercase();
                if !validate_video_profile(&p) {
                    return Err("Profile 无效".to_string());
                }
                Some(p)
            } else {
                None
            };
            let level = if options.set_level {
                let l = options.video_level.as_deref().unwrap_or("4.0");
                if !validate_video_level(l) {
                    return Err("Level 无效".to_string());
                }
                Some(l.to_string())
            } else {
                None
            };
            VideoRegionEncode {
                codec: "h264".to_string(),
                quality: Some(80),
                bitrate: None,
                profile,
                level,
                mute: true,
                scale_width: 0,
                scale_height: 0,
                framerate: 0.0,
            }
        };
        if encode.mute {
            args.push("-an".to_string());
        } else {
            args.extend(["-map".to_string(), "0:a?".to_string()]);
        }
        let hevc = encode.codec == "hevc";
        append_video_encode_args(
            &mut args,
            if hevc { "hevc" } else { "h264" },
            encode.quality,
            encode.bitrate.as_deref(),
            encode.profile.as_deref(),
            encode.level.as_deref(),
            hevc,
        );
        if let Some(fps) = out_fps {
            args.push("-r".to_string());
            args.push(fps.to_string());
        }
    }

    args.push("-y".to_string());
    args.push(options.output_path.clone());

    let _ = hw::ensure_detected(&app, false).await;
    let label = if is_image {
        "双图拼接".to_string()
    } else {
        "双视频拼接".to_string()
    };
    emit_progress(&app, "process-progress", 1, 1, &label, "processing", 0.0);
    let app_for_cb = app.clone();
    let label_cb = label.clone();
    let on_progress: Arc<dyn Fn(f64) + Send + Sync> = Arc::new(move |file_pct: f64| {
        emit_progress(
            &app_for_cb,
            "process-progress",
            1,
            1,
            &label_cb,
            "processing",
            file_pct,
        );
    });
    let run_result = if is_image {
        let r = run_ffmpeg_with_fallback_progress(&app, &args, None).await;
        if r.is_ok() {
            on_progress(100.0);
        }
        r
    } else {
        run_ffmpeg_with_fallback_progress(&app, &args, Some(on_progress)).await
    };
    if let Err(e) = run_result {
        let msg = format!("拼接失败: {}", e);
        logger::error(&msg);
        return Err(msg);
    }

    emit_progress(&app, "process-progress", 1, 1, &label, "completed", 100.0);
    let msg = format!("拼接完成: {}", options.output_path);
    logger::info(&msg);
    Ok(msg)
}

fn join_bg_color(background: &str, is_image: bool) -> Result<String, String> {
    let bg = background.trim().to_lowercase();
    match bg.as_str() {
        "transparent" if is_image => Ok("black@0".to_string()),
        "transparent" => Ok("black".to_string()),
        "#ffffff" | "white" => Ok("white".to_string()),
        "#000000" | "black" | "" => Ok("black".to_string()),
        s if s.starts_with('#') && s.len() == 7 => {
            let hex = &s[1..];
            if hex.chars().all(|c| c.is_ascii_hexdigit()) {
                Ok(format!("0x{}", hex))
            } else {
                Err("背景色无效".to_string())
            }
        }
        _ => Err("背景色无效".to_string()),
    }
}

fn join_item_scale_filter(fit: &str, w: u32, h: u32, pad_color: &str) -> Result<String, String> {
    let w = even_dim(w);
    let h = even_dim(h);
    match fit {
        "fill" => Ok(format!("scale={}:{}:flags=bicubic,setsar=1", w, h)),
        "cover" => Ok(format!(
            "scale={}:{}:force_original_aspect_ratio=increase:flags=bicubic,crop={}:{},setsar=1",
            w, h, w, h
        )),
        "contain" => Ok(format!(
            "scale={}:{}:force_original_aspect_ratio=decrease:flags=bicubic,pad={}:{}:(ow-iw)/2:(oh-ih)/2:color={},setsar=1",
            w, h, w, h, pad_color
        )),
        _ => Err(format!("不支持的填充模式: {}", fit)),
    }
}

/// 模糊强度限制在合理范围，避免导出过慢或无效
fn normalize_blur_sigma(sigma: f64) -> f64 {
    if !sigma.is_finite() {
        return 20.0;
    }
    sigma.clamp(1.0, 50.0)
}

fn join_item_blur_segment(blur: bool, sigma: f64) -> String {
    if !blur {
        return String::new();
    }
    let s = normalize_blur_sigma(sigma);
    format!(",gblur=sigma={:.1}", s)
}

fn resolve_join_output_kind(items: &[crate::types::JoinItem]) -> String {
    if items.iter().any(|i| i.media_kind == "video") {
        "video".to_string()
    } else {
        "image".to_string()
    }
}

fn validate_join_options(options: &JoinOptions) -> Result<String, String> {
    if options.output_path.trim().is_empty() {
        return Err("输出路径不能为空".to_string());
    }
    if options.canvas_width < 2 || options.canvas_height < 2 {
        return Err("画布尺寸无效".to_string());
    }
    if options.canvas_width > 7680 || options.canvas_height > 7680 {
        return Err("画布尺寸过大".to_string());
    }
    if options.items.is_empty() {
        return Err("请至少添加一个素材".to_string());
    }
    if options.items.len() > 6 {
        return Err("自定义拼接最多支持 6 个素材".to_string());
    }

    for (index, item) in options.items.iter().enumerate() {
        if item.path.trim().is_empty() {
            return Err(format!("第 {} 个素材路径为空", index + 1));
        }
        if item.width < 2 || item.height < 2 {
            return Err(format!("第 {} 个素材尺寸无效", index + 1));
        }
        if !PathBuf::from(&item.path).is_file() {
            return Err(format!("第 {} 个文件不存在: {}", index + 1, item.name));
        }
        if !matches!(item.fit.as_str(), "cover" | "contain" | "fill") {
            return Err(format!("第 {} 个素材填充模式无效", index + 1));
        }
        if item.media_kind != "image" && item.media_kind != "video" {
            return Err(format!("第 {} 个素材类型无效", index + 1));
        }
    }

    let output_kind = resolve_join_output_kind(&options.items);
    Ok(output_kind)
}

#[tauri::command]
pub async fn join_media(app: AppHandle, options: JoinOptions) -> Result<String, String> {
    let output_kind = match validate_join_options(&options) {
        Ok(k) => k,
        Err(e) => {
            logger::warn(format!("自定义拼接参数无效: {}", e));
            return Err(e);
        }
    };
    let is_image = output_kind == "image";
    logger::info(format!(
        "开始自定义拼接 items={} canvas={}x{} -> {}",
        options.items.len(),
        options.canvas_width,
        options.canvas_height,
        options.output_path
    ));

    if let Some(parent) = PathBuf::from(&options.output_path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let canvas_w = even_dim(options.canvas_width);
    let canvas_h = even_dim(options.canvas_height);
    let bg = join_bg_color(&options.background, is_image)?;
    let pad_color = bg.clone();

    let mut items = options.items.clone();
    items.sort_by_key(|i| i.z);

    let out_fps = if is_image {
        None
    } else {
        studio_fps(options.video.as_ref(), options.output_fps)
    };
    let extra_scale = if is_image {
        options.image.as_ref().and_then(|image| {
            resize_pair(image.resize, image.target_width, image.target_height)
        })
    } else {
        options.video.as_ref().and_then(|video| {
            resize_pair(video.resize, video.target_width, video.target_height)
        })
    };

    let mut filter_parts: Vec<String> = Vec::new();
    let base_dur = if is_image { "1" } else { "999999" };
    let base_fmt = if is_image && options.background.trim().eq_ignore_ascii_case("transparent") {
        "format=rgba"
    } else {
        "format=yuv420p"
    };
    // 底图与输出帧率一致，避免 overlay 时间基错乱
    let base_rate = match out_fps {
        Some(fps) => format!(":r={}", fps),
        None => String::new(),
    };
    filter_parts.push(format!(
        "color=c={}:s={}x{}:d={}{},{}[base]",
        bg, canvas_w, canvas_h, base_dur, base_rate, base_fmt
    ));

    for (i, item) in items.iter().enumerate() {
        let scale = join_item_scale_filter(&item.fit, item.width, item.height, &pad_color)?;
        let blur = join_item_blur_segment(item.blur, item.blur_sigma);
        // 视频输出：各图层统一 fps（不足目标帧率时补帧），再统一像素格式
        // 模糊接在 scale 之后、fps 之前，作用范围即该图层矩形
        let chain = if let Some(fps) = out_fps {
            format!(
                "{}{},{},{}",
                scale,
                blur,
                fps_filter_segment(fps),
                base_fmt
            )
        } else {
            format!("{}{},{}", scale, blur, base_fmt)
        };
        filter_parts.push(format!("[{}:v]{}[v{}]", i, chain, i));
    }

    let mut prev = "base".to_string();
    for (i, item) in items.iter().enumerate() {
        let out = if i + 1 == items.len() {
            "outv".to_string()
        } else {
            format!("b{}", i)
        };
        // 视频输出：shortest=1，时长由最短视频轨决定（静图 loop 不会先结束）
        let shortest = if is_image { "" } else { ":shortest=1" };
        filter_parts.push(format!(
            "[{}][v{}]overlay={}:{}{}[{}]",
            prev, i, item.x, item.y, shortest, out
        ));
        prev = out;
    }

    if let Some((width, height)) = extra_scale {
        filter_parts.push(format!(
            "[outv]scale={}:{},setsar=1[outv2]",
            width, height
        ));
    }
    let map_label = if extra_scale.is_some() {
        "[outv2]"
    } else {
        "[outv]"
    };
    let filter = filter_parts.join(";");

    let mut args: Vec<String> = Vec::new();
    for item in &items {
        // 混合/视频输出时，图片需 loop，否则 overlay 只有一帧
        if !is_image && item.media_kind == "image" {
            args.push("-loop".to_string());
            args.push("1".to_string());
        }
        args.push("-i".to_string());
        args.push(item.path.clone());
    }
    args.push("-filter_complex".to_string());
    args.push(filter);
    args.push("-map".to_string());
    args.push(map_label.to_string());

    if is_image {
        args.extend([
            "-frames:v".to_string(),
            "1".to_string(),
            "-pix_fmt".to_string(),
            if options.background.trim().eq_ignore_ascii_case("transparent") {
                "rgba".to_string()
            } else {
                "rgb24".to_string()
            },
        ]);
        args.extend(image_quality_args(
            &options.output_path,
            options.image.as_ref(),
        ));
    } else {
        let audio_index = items.iter().position(|item| item.media_kind == "video");
        let encode = if options.video.is_some() {
            let source = if let Some(index) = audio_index {
                probe_video_codec(&app, &items[index].path)
                    .await
                    .unwrap_or_default()
            } else {
                String::new()
            };
            build_ratio_video_encode(options.video.as_ref(), &source)
        } else {
            let profile = if options.set_level {
                let p = options
                    .video_profile
                    .as_deref()
                    .unwrap_or("high")
                    .to_lowercase();
                if !validate_video_profile(&p) {
                    return Err("Profile 无效".to_string());
                }
                Some(p)
            } else {
                None
            };
            let level = if options.set_level {
                let l = options.video_level.as_deref().unwrap_or("4.0");
                if !validate_video_level(l) {
                    return Err("Level 无效".to_string());
                }
                Some(l.to_string())
            } else {
                None
            };
            VideoRegionEncode {
                codec: "h264".to_string(),
                quality: Some(80),
                bitrate: None,
                profile,
                level,
                mute: true,
                scale_width: 0,
                scale_height: 0,
                framerate: 0.0,
            }
        };
        if encode.mute {
            args.push("-an".to_string());
        } else if let Some(index) = audio_index {
            args.extend(["-map".to_string(), format!("{index}:a?")]);
        }
        let hevc = encode.codec == "hevc";
        append_video_encode_args(
            &mut args,
            if hevc { "hevc" } else { "h264" },
            encode.quality,
            encode.bitrate.as_deref(),
            encode.profile.as_deref(),
            encode.level.as_deref(),
            hevc,
        );
        args.extend(["-movflags".to_string(), "+faststart".to_string()]);
        if let Some(fps) = out_fps {
            args.push("-r".to_string());
            args.push(fps.to_string());
        }
    }

    args.push("-y".to_string());
    args.push(options.output_path.clone());

    let _ = hw::ensure_detected(&app, false).await;
    let label = "自定义拼接".to_string();
    emit_progress(&app, "process-progress", 1, 1, &label, "processing", 0.0);
    let app_for_cb = app.clone();
    let label_cb = label.clone();
    let on_progress: Arc<dyn Fn(f64) + Send + Sync> = Arc::new(move |file_pct: f64| {
        emit_progress(
            &app_for_cb,
            "process-progress",
            1,
            1,
            &label_cb,
            "processing",
            file_pct,
        );
    });
    let run_result = if is_image {
        let r = run_ffmpeg_with_fallback_progress(&app, &args, None).await;
        if r.is_ok() {
            on_progress(100.0);
        }
        r
    } else {
        run_ffmpeg_with_fallback_progress(&app, &args, Some(on_progress)).await
    };
    if let Err(e) = run_result {
        let msg = format!("自定义拼接失败: {}", e);
        logger::error(&msg);
        return Err(msg);
    }

    emit_progress(&app, "process-progress", 1, 1, &label, "completed", 100.0);
    let msg = format!("自定义拼接完成: {}", options.output_path);
    logger::info(&msg);
    Ok(msg)
}

fn validate_merge_options(options: &VideoMergeOptions) -> Result<(), String> {
    if options.output_path.trim().is_empty() {
        return Err("输出路径不能为空".to_string());
    }

    for (index, slot) in options.slots.iter().enumerate() {
        if slot.path.trim().is_empty() {
            return Err(format!("请为第 {} 个坑位选择文件", index + 1));
        }
        if slot.width == 0 || slot.height == 0 {
            return Err(format!("第 {} 个坑位尺寸无效", index + 1));
        }
        if !PathBuf::from(&slot.path).is_file() {
            return Err(format!("第 {} 个文件不存在", index + 1));
        }
    }

    match options.layout.as_str() {
        "vertical" if options.slots[0].width != options.slots[1].width => {
            Err("上下拼接时两个坑位宽度必须一致".to_string())
        }
        "horizontal" if options.slots[0].height != options.slots[1].height => {
            Err("左右拼接时两个坑位高度必须一致".to_string())
        }
        "vertical" | "horizontal" => {
            if options.output_width.is_some() != options.output_height.is_some() {
                return Err("输出宽高必须同时填写".to_string());
            }
            if matches!(options.output_width, Some(0)) || matches!(options.output_height, Some(0)) {
                return Err("输出分辨率无效".to_string());
            }
            Ok(())
        }
        _ => Err("拼接布局无效".to_string()),
    }
}

#[tauri::command]
pub fn delete_listed_file(path: String, root_dir: String) -> Result<(), String> {
    let root = PathBuf::from(&root_dir);
    if !root.is_dir() {
        return Err("目录不存在".to_string());
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("无法解析目录: {}", e))?;

    let file = PathBuf::from(&path);
    if !file.is_file() {
        return Err("文件不存在".to_string());
    }
    let file = file
        .canonicalize()
        .map_err(|e| format!("无法解析文件: {}", e))?;
    if file == root || !file.starts_with(&root) {
        logger::warn(format!("拒绝删除目录外文件: {}", file.display()));
        return Err("只能删除当前列表目录中的文件".to_string());
    }

    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let allowed = IMAGE_EXTENSIONS.contains(&ext.as_str())
        || VIDEO_EXTENSIONS.contains(&ext.as_str());
    if !allowed {
        return Err("只能删除图片或视频文件".to_string());
    }

    std::fs::remove_file(&file).map_err(|e| format!("删除失败: {}", e))?;
    logger::info(format!("已删除文件 {}", file.display()));
    Ok(())
}

#[tauri::command]
pub fn open_folder(path: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn start_upload_server(input_dir: String) -> Result<String, String> {
    match crate::upload_server::start_server(input_dir) {
        Ok(url) => {
            logger::info(format!("上传服务: {}", url));
            Ok(url)
        }
        Err(e) => {
            logger::error(format!("启动上传服务失败: {}", e));
            Err(e)
        }
    }
}

#[tauri::command]
pub fn get_log_path() -> Result<String, String> {
    logger::log_path()
        .map(|p| p.to_string_lossy().to_string())
        .ok_or_else(|| "日志尚未初始化".to_string())
}

#[tauri::command]
pub fn read_logs(max_bytes: Option<u64>) -> Result<String, String> {
    logger::read_logs(max_bytes)
}

#[tauri::command]
pub fn clear_logs() -> Result<(), String> {
    logger::clear_logs()
}

#[tauri::command]
pub fn export_logs(dest: String) -> Result<(), String> {
    if dest.trim().is_empty() {
        return Err("导出路径不能为空".to_string());
    }
    logger::export_logs(&dest)
}

#[tauri::command]
pub fn open_logs_dir() -> Result<(), String> {
    let dir = logger::logs_dir().ok_or_else(|| "日志尚未初始化".to_string())?;
    open_folder(dir.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::{compute_cover_crop, offset_origin};

    #[test]
    fn zero_offset_matches_integer_center() {
        assert_eq!(offset_origin(480, 0.0), 240);
        assert_eq!(offset_origin(7, 0.0), 3);
        assert_eq!(offset_origin(0, 40.0), 0);
        assert_eq!(offset_origin(480, 100.0), 480);
        assert_eq!(offset_origin(480, -100.0), 0);
        assert_eq!(offset_origin(480, 50.0), 360);
    }

    #[test]
    fn cover_crop_center_is_unchanged() {
        // 1920x1080 → 1:1，左右裁，垂直没有多余边距
        assert_eq!(compute_cover_crop(1920, 1080, 1.0, 0.0, 0.0), (1080, 1080, 420, 0));
        // 向右偏满：裁切框贴右
        assert_eq!(
            compute_cover_crop(1920, 1080, 1.0, 100.0, 0.0),
            (1080, 1080, 840, 0)
        );
        // 1080x1920 → 1:1，上下裁
        assert_eq!(compute_cover_crop(1080, 1920, 1.0, 0.0, 0.0), (1080, 1080, 0, 420));
        assert_eq!(
            compute_cover_crop(1080, 1920, 1.0, 0.0, 100.0),
            (1080, 1080, 0, 840)
        );
        // 靠上：保留顶部文字
        assert_eq!(compute_cover_crop(1080, 1920, 1.0, 0.0, -100.0), (1080, 1080, 0, 0));
    }
}
