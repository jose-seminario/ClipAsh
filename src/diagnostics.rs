//! System requirements analyzer for ClipAsh (OS, GPU/D3D11, HDR state, hardware encoders,
//! WASAPI audio/mic, Media Foundation AAC, FFmpeg, disk space, and PDH counters).

use crate::buffer::VideoCodec;
use crate::capture::dxgi::find_output_with_monitor;
use crate::capture::{is_hdr_format, windows_build_number, WIN11_22H2_BUILD};
use crate::detector::GpuUsageMonitor;
use crate::encode::mf_audio::MfAacEncoder;
use crate::encode::mf_video::MfVideoEncoder;
use crate::encode::MfSession;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11VideoDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

/// Prevents flashing a console window when probing CLI tools (`ffmpeg`/`ffprobe`).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Minimum recommended free disk space (1 GiB) for comfortable clip saving.
const MIN_RECOMMENDED_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// Severity level for each requirement check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// Requirement is fully satisfied.
    Ok,
    /// Optional feature or non-fatal notice (ClipAsh still works).
    Warning,
    /// Required component missing or incompatible.
    Missing,
}

/// Single diagnostic check result.
#[derive(Debug, Clone)]
pub struct RequirementCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    pub how_to_fix: Option<String>,
}

/// Aggregated report produced by [`run_requirements_scan`].
#[derive(Debug, Clone)]
pub struct RequirementsReport {
    pub checks: Vec<RequirementCheck>,
    pub missing_count: usize,
    pub warning_count: usize,
}

impl RequirementsReport {
    /// Short banner summary for the dialog header.
    pub fn summary_line(&self) -> String {
        if self.missing_count > 0 {
            format!(
                "FALTAN {} requisito(s) obligatorio(s) y hay {} aviso(s). Revisa cómo instalarlos abajo.",
                self.missing_count, self.warning_count
            )
        } else if self.warning_count > 0 {
            format!(
                "LISTO PARA GRABAR — Todo lo obligatorio está instalado ({} aviso(s) opcional(es)).",
                self.warning_count
            )
        } else {
            "TODO PERFECTO — Tu PC cumple el 100% de los requisitos de ClipAsh.".to_string()
        }
    }

    /// Formats the complete diagnostic report with CRLF line endings for Win32 `EDIT` controls.
    pub fn format_crlf(&self) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("=== RESUMEN ===\r\n");
        out.push_str(&self.summary_line());
        out.push_str("\r\n\r\n=== DETALLE POR COMPONENTE ===\r\n");

        for c in &self.checks {
            let tag = match c.status {
                CheckStatus::Ok => "[  OK  ]",
                CheckStatus::Warning => "[AVISO ]",
                CheckStatus::Missing => "[FALTA ]",
            };
            out.push_str(&format!("{tag} {}: {}\r\n", c.name, c.detail));
        }

        let actionable: Vec<&RequirementCheck> = self
            .checks
            .iter()
            .filter(|c| c.status != CheckStatus::Ok && c.how_to_fix.is_some())
            .collect();

        if !actionable.is_empty() {
            out.push_str("\r\n=== QUÉ FALTA Y CÓMO INSTALARLO / SOLUCIONARLO ===\r\n");
            for (i, c) in actionable.iter().enumerate() {
                let kind = if c.status == CheckStatus::Missing {
                    "OBLIGATORIO"
                } else {
                    "OPCIONAL / AVISO"
                };
                out.push_str(&format!("\r\n{}) {} ({kind}):\r\n", i + 1, c.name));
                if let Some(fix) = &c.how_to_fix {
                    for line in fix.lines() {
                        out.push_str("   ");
                        out.push_str(line);
                        out.push_str("\r\n");
                    }
                }
            }
        } else {
            out.push_str(
                "\r\nNo necesitas instalar nada adicional. Pulsa Re-Analizar si cambias monitor, GPU o drivers.\r\n",
            );
        }

        out
    }
}

/// Runs a complete live hardware & software requirement check on the current Windows PC.
pub fn run_requirements_scan(output_dir: &Path) -> RequirementsReport {
    let mut checks = Vec::with_capacity(11);

    // 1. OS version & capture backend support
    let build = windows_build_number();
    if build >= WIN11_22H2_BUILD {
        checks.push(RequirementCheck {
            name: "Sistema Operativo".into(),
            status: CheckStatus::Ok,
            detail: format!("Windows 11 Build {build} (WGC sin borde amarillo + DXGI)"),
            how_to_fix: None,
        });
    } else if build >= 19041 {
        checks.push(RequirementCheck {
            name: "Sistema Operativo".into(),
            status: CheckStatus::Ok,
            detail: format!("Windows 10/11 Build {build} (captura vía DXGI Desktop Duplication)"),
            how_to_fix: None,
        });
    } else {
        checks.push(RequirementCheck {
            name: "Sistema Operativo".into(),
            status: CheckStatus::Missing,
            detail: format!("Build detectada: {build} (se requiere Windows 10 2004+ / Windows 11)"),
            how_to_fix: Some(
                "Actualiza Windows mediante Windows Update a Windows 10 (build 19041+) o Windows 11."
                    .into(),
            ),
        });
    }

    // 2. GPU / Direct3D 11 / VideoProcessor + 3. Monitor & HDR state
    match find_output_with_monitor(0) {
        Ok((adapter, _out1, info, _hmon, w, h, fmt)) => {
            let mut dev_opt: Option<ID3D11Device> = None;
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let d3d_ok = unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    None,
                )
            };
            match d3d_ok {
                Ok(()) => {
                    let has_vp = dev_opt
                        .as_ref()
                        .is_some_and(|d| d.cast::<ID3D11VideoDevice>().is_ok());
                    if has_vp {
                        checks.push(RequirementCheck {
                            name: "GPU y Direct3D 11 Video".into(),
                            status: CheckStatus::Ok,
                            detail: format!(
                                "{} (conversión GPU NV12 BT.709 soportada)",
                                info.description
                            ),
                            how_to_fix: None,
                        });
                    } else {
                        checks.push(RequirementCheck {
                            name: "GPU y Direct3D 11 Video".into(),
                            status: CheckStatus::Missing,
                            detail: format!(
                                "{} no expone ID3D11VideoDevice",
                                info.description
                            ),
                            how_to_fix: Some(
                                "Instala el driver oficial más reciente de tu GPU (NVIDIA / AMD / Intel) y reinicia el PC."
                                    .into(),
                            ),
                        });
                    }
                }
                Err(e) => {
                    checks.push(RequirementCheck {
                        name: "GPU y Direct3D 11 Video".into(),
                        status: CheckStatus::Missing,
                        detail: format!("No se pudo inicializar D3D11 en {}: {e}", info.description),
                        how_to_fix: Some(
                            "Actualiza los drivers de tu tarjeta gráfica (NVIDIA App / AMD Adrenalin / Intel Graphics)."
                                .into(),
                        ),
                    });
                }
            }

            if is_hdr_format(fmt) {
                checks.push(RequirementCheck {
                    name: "Monitor y Rango SDR".into(),
                    status: CheckStatus::Warning,
                    detail: format!("Monitor principal {w}x{h} con HDR activo ({fmt:?})"),
                    how_to_fix: Some(
                        "ClipAsh V1 graba en SDR 8-bit BT.709. Desactiva HDR en:\nConfiguración de Windows -> Sistema -> Pantalla -> Usar HDR -> Desactivado."
                            .into(),
                    ),
                });
            } else {
                checks.push(RequirementCheck {
                    name: "Monitor y Rango SDR".into(),
                    status: CheckStatus::Ok,
                    detail: format!("Monitor principal {w}x{h} en SDR (calidad nativa 1:1)"),
                    how_to_fix: None,
                });
            }
        }
        Err(e) => {
            checks.push(RequirementCheck {
                name: "GPU y Monitor DXGI".into(),
                status: CheckStatus::Missing,
                detail: format!("No se detectó salida DXGI activa: {e}"),
                how_to_fix: Some(
                    "Verifica que el monitor esté conectado a la GPU y que el driver de video esté instalado."
                        .into(),
                ),
            });
        }
    }

    // COM + Media Foundation checks (run on a short worker thread with COINIT_MULTITHREADED so we
    // never interfere with the Win32 UI thread's STA apartment).
    let mf_checks = std::thread::spawn(probe_com_and_mf_requirements)
        .join()
        .unwrap_or_else(|_| {
            vec![RequirementCheck {
                name: "Media Foundation y WASAPI".into(),
                status: CheckStatus::Missing,
                detail: "Error interno al consultar Media Foundation / WASAPI.".into(),
                how_to_fix: Some("Reinicia ClipAsh y vuelve a pulsar Re-Analizar.".into()),
            }]
        });
    checks.extend(mf_checks);

    // 9. FFmpeg / FFprobe (optional, needed for Discord <10 MB compression)
    let ffmpeg_ver = probe_cli_version("ffmpeg");
    let ffprobe_ver = probe_cli_version("ffprobe");
    match (ffmpeg_ver, ffprobe_ver) {
        (Some(fv), Some(_)) => {
            checks.push(RequirementCheck {
                name: "FFmpeg + FFprobe (Discord <10 MB)".into(),
                status: CheckStatus::Ok,
                detail: fv,
                how_to_fix: None,
            });
        }
        _ => {
            checks.push(RequirementCheck {
                name: "FFmpeg + FFprobe (Discord <10 MB)".into(),
                status: CheckStatus::Warning,
                detail: "No encontrado en PATH (grabar clips funciona igual, solo falta el compresor Discord <10 MB)".into(),
                how_to_fix: Some(
                    "Abre PowerShell o CMD y ejecuta:\nwinget install Gyan.FFmpeg\nLuego cierra y vuelve a abrir ClipAsh y pulsa Re-Analizar."
                        .into(),
                ),
            });
        }
    }

    // 10. Free disk space on Clips folder
    checks.push(check_disk_space(output_dir));

    // 11. PDH GPU 3D counters (optional heuristic for Auto game mode)
    if GpuUsageMonitor::new().is_some() {
        checks.push(RequirementCheck {
            name: "Contadores GPU PDH (Modo Auto)".into(),
            status: CheckStatus::Ok,
            detail: "Contadores engtype_3D / engtype_Compute disponibles".into(),
            how_to_fix: None,
        });
    } else {
        checks.push(RequirementCheck {
            name: "Contadores GPU PDH (Modo Auto)".into(),
            status: CheckStatus::Warning,
            detail: "PDH no respondió (ClipAsh usará fallback por pantalla completa >= 95%)".into(),
            how_to_fix: Some(
                "Opcional: si quieres reactivar contadores de Windows, abre PowerShell como Administrador y ejecuta:\nlodctr /R"
                    .into(),
            ),
        });
    }

    let missing_count = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Missing)
        .count();
    let warning_count = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warning)
        .count();

    RequirementsReport {
        checks,
        missing_count,
        warning_count,
    }
}

fn probe_com_and_mf_requirements() -> Vec<RequirementCheck> {
    let mut out = Vec::with_capacity(5);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    // Media Foundation session + H.264 / HEVC / AAC encoders
    match MfSession::startup() {
        Ok(_mf) => {
            if MfVideoEncoder::probe_hardware_codec(VideoCodec::H264) {
                out.push(RequirementCheck {
                    name: "Encoder Hardware H.264 (NVENC/VCN/QSV)".into(),
                    status: CheckStatus::Ok,
                    detail: "Encoder hardware H.264 detectado y listo".into(),
                    how_to_fix: None,
                });
            } else {
                out.push(RequirementCheck {
                    name: "Encoder Hardware H.264 (NVENC/VCN/QSV)".into(),
                    status: CheckStatus::Missing,
                    detail: "No se encontró MFT hardware H.264".into(),
                    how_to_fix: Some(
                        "Instala o actualiza los drivers oficiales de tu GPU:\n- NVIDIA: https://www.nvidia.com/drivers\n- AMD: https://www.amd.com/support\n- Intel: https://www.intel.com/download-center"
                            .into(),
                    ),
                });
            }

            if MfVideoEncoder::probe_hardware_codec(VideoCodec::Hevc) {
                out.push(RequirementCheck {
                    name: "Encoder Hardware HEVC / H.265".into(),
                    status: CheckStatus::Ok,
                    detail: "Encoder hardware HEVC soportado (ideal para 1440p / 4K)".into(),
                    how_to_fix: None,
                });
            } else {
                out.push(RequirementCheck {
                    name: "Encoder Hardware HEVC / H.265".into(),
                    status: CheckStatus::Warning,
                    detail: "HEVC hardware no disponible (ClipAsh usará H.264 automáticamente)".into(),
                    how_to_fix: Some(
                        "Opcional para 1440p/4K: actualiza el driver de tu GPU o instala 'HEVC Video Extensions' desde Microsoft Store."
                            .into(),
                    ),
                });
            }

            match MfAacEncoder::new(48_000, 2, 192_000, Some(0)) {
                Ok(_) => out.push(RequirementCheck {
                    name: "Encoder Audio AAC-LC (Media Foundation)".into(),
                    status: CheckStatus::Ok,
                    detail: "Microsoft AAC Encoder MFT 48 kHz estéreo disponible".into(),
                    how_to_fix: None,
                }),
                Err(e) => out.push(RequirementCheck {
                    name: "Encoder Audio AAC-LC (Media Foundation)".into(),
                    status: CheckStatus::Missing,
                    detail: format!("No se pudo abrir el encoder AAC de Windows: {e}"),
                    how_to_fix: Some(
                        "Si usas Windows 10/11 edición 'N', instala el Media Feature Pack:\nConfiguración -> Sistema -> Características opcionales -> Agregar -> Paquete de características multimedia."
                            .into(),
                    ),
                }),
            }
        }
        Err(e) => {
            out.push(RequirementCheck {
                name: "Windows Media Foundation".into(),
                status: CheckStatus::Missing,
                detail: format!("MFStartup falló: {e}"),
                how_to_fix: Some(
                    "Instala el Media Feature Pack en Configuración -> Sistema -> Características opcionales y reinicia."
                        .into(),
                ),
            });
        }
    }

    // WASAPI loopback (game audio) + mic
    match unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    } {
        Ok(enumerator) => {
            match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
                Ok(_) => out.push(RequirementCheck {
                    name: "Audio del juego (WASAPI Loopback)".into(),
                    status: CheckStatus::Ok,
                    detail: "Dispositivo de salida predeterminado listo".into(),
                    how_to_fix: None,
                }),
                Err(e) => out.push(RequirementCheck {
                    name: "Audio del juego (WASAPI Loopback)".into(),
                    status: CheckStatus::Missing,
                    detail: format!("No hay dispositivo de salida de audio activo: {e}"),
                    how_to_fix: Some(
                        "Conecta auriculares o altavoces y selecciónalos en:\nConfiguración -> Sistema -> Sonido -> Elegir dónde reproducir sonido."
                            .into(),
                    ),
                }),
            }

            match unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) } {
                Ok(_) => out.push(RequirementCheck {
                    name: "Micrófono (pista separada opcional)".into(),
                    status: CheckStatus::Ok,
                    detail: "Micrófono predeterminado detectado".into(),
                    how_to_fix: None,
                }),
                Err(_) => out.push(RequirementCheck {
                    name: "Micrófono (pista separada opcional)".into(),
                    status: CheckStatus::Warning,
                    detail: "No se detectó micrófono predeterminado (opcional si no grabas voz)".into(),
                    how_to_fix: Some(
                        "Si quieres grabar tu voz en pista separada:\n1) Conecta tu micrófono y actívalo en Configuración -> Sistema -> Sonido.\n2) Verifica permisos en Configuración -> Privacidad y seguridad -> Micrófono."
                            .into(),
                    ),
                }),
            }
        }
        Err(e) => {
            out.push(RequirementCheck {
                name: "Sistema de Audio WASAPI".into(),
                status: CheckStatus::Missing,
                detail: format!("No se pudo inicializar MMDeviceEnumerator: {e}"),
                how_to_fix: Some(
                    "Verifica que el servicio 'Audio de Windows' (Audiosrv) esté en ejecución en services.msc."
                        .into(),
                ),
            });
        }
    }

    unsafe {
        CoUninitialize();
    }
    out
}

fn probe_cli_version(program: &str) -> Option<String> {
    let out = Command::new(program)
        .arg("-version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("instalado")
        .trim()
        .to_string();
    Some(first)
}

fn check_disk_space(output_dir: &Path) -> RequirementCheck {
    let probe_path = if output_dir.exists() {
        output_dir
    } else {
        output_dir
            .parent()
            .filter(|p| p.exists())
            .unwrap_or_else(|| Path::new("."))
    };
    let wide: Vec<u16> = probe_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut free_bytes: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None).is_ok()
    };
    if !ok {
        return RequirementCheck {
            name: "Espacio libre en disco".into(),
            status: CheckStatus::Warning,
            detail: format!("No se pudo consultar el espacio en {}", output_dir.display()),
            how_to_fix: Some(
                "Asegúrate de que la Carpeta de salida apunte a un disco válido con al menos 1 GB libre."
                    .into(),
            ),
        };
    }

    let free_gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if free_bytes >= MIN_RECOMMENDED_FREE_BYTES {
        RequirementCheck {
            name: "Espacio libre en disco".into(),
            status: CheckStatus::Ok,
            detail: format!("{free_gb:.1} GB libres en {}", probe_path.display()),
            how_to_fix: None,
        }
    } else {
        RequirementCheck {
            name: "Espacio libre en disco".into(),
            status: CheckStatus::Missing,
            detail: format!("Solo {free_gb:.2} GB libres (se recomienda >= 1.0 GB)"),
            how_to_fix: Some(
                "Libera espacio en el disco o cambia 'Carpeta de salida' en Ajustes a otra unidad con espacio libre."
                    .into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_summary_and_formatting_reflect_counts() {
        let rep = RequirementsReport {
            checks: vec![
                RequirementCheck {
                    name: "GPU".into(),
                    status: CheckStatus::Ok,
                    detail: "RTX OK".into(),
                    how_to_fix: None,
                },
                RequirementCheck {
                    name: "FFmpeg".into(),
                    status: CheckStatus::Warning,
                    detail: "No encontrado".into(),
                    how_to_fix: Some("winget install Gyan.FFmpeg".into()),
                },
            ],
            missing_count: 0,
            warning_count: 1,
        };
        let txt = rep.format_crlf();
        assert!(txt.contains("LISTO PARA GRABAR"));
        assert!(txt.contains("[  OK  ] GPU: RTX OK"));
        assert!(txt.contains("[AVISO ] FFmpeg: No encontrado"));
        assert!(txt.contains("winget install Gyan.FFmpeg"));
    }

    #[test]
    fn live_requirements_scan_runs_cleanly_on_host() {
        let rep = run_requirements_scan(Path::new("."));
        assert!(rep.checks.len() >= 8);
        assert!(!rep.format_crlf().is_empty());
    }
}
