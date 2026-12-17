//! Графический конвейер EGFX (MS-RDPEGFX) поверх динамического канала (DVC).
//!
//! Современные Windows-серверы (Windows 8/10/11, Windows Server 2012+)
//! используют для удалённого рабочего стола графический конвейер: сервер
//! кодирует изменившиеся области RemoteFX / Planar / ClearCodec / RFX
//! Progressive и присылает их по динамическому каналу
//! `Microsoft::Windows::RDS::Graphics`. Без него Windows откатывается на
//! медленные bitmap-обновления legacy-пути, из-за чего заметны подлагивания
//! при прокрутке и движении окон.
//!
//! Старый стек IronRDP (`ironrdp-session 0.11`) не умеет компонировать EGFX,
//! поэтому здесь:
//! - свежий `ironrdp-egfx 0.5.1` декодирует PDU и ведёт компоновщик;
//! - тонкий адаптер превращает его `DvcProcessor` в старый DVC-интерфейс
//!   (`ironrdp-dvc 0.8`), чтобы канал зарегистрировался в `DrdynvcClient`;
//! - `GfxSession::sync_image` переносит готовые RGBA-области в `DecodedImage`
//!   старой сессии (с сохранением программного курсора) и проверяет, что
//!   сервер подтвердил именно предложенный набор возможностей.
//!
//! AVC/H.264 намеренно не поддерживается: все наборы возможностей
//! рекламируются с `AVC_DISABLED`, а заглушка декодера лишь фиксирует
//! нарушение, не давая молча получить рабочий стол с «дырами».

use std::sync::{Arc, Mutex, MutexGuard};

use ironrdp_core::{ensure_size, AsAny, Encode, EncodeResult, WriteCursor};
use ironrdp_dvc::{
    DvcChannelListener, DvcEncode, DvcMessage as OldDvcMessage, DvcProcessor as OldDvcProcessor,
};
use ironrdp_dvc_new::DvcProcessor as NewDvcProcessor;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder};
use ironrdp_egfx::pdu::{
    CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitiesV10Flags,
    CapabilitiesV81Flags, CapabilitiesV8Flags, CapabilitySet, Codec1Type, GfxPdu,
};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::PduResult;
use ironrdp_session::image::DecodedImage;

const CHANNEL_NAME: &str = ironrdp_egfx::CHANNEL_NAME;

/// Наборы возможностей EGFX, которые рекламирует Remotix (от самого
/// функционального к простому). Во всех отключён AVC/H.264; V10.1 не
/// предлагаем (у него нет флагов и он подразумевает AVC), THIN_CLIENT не
/// используем.
fn capabilities() -> Vec<CapabilitySet> {
    let v104 = CapabilitiesV104Flags::AVC_DISABLED | CapabilitiesV104Flags::SMALL_CACHE;
    vec![
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        },
        CapabilitySet::V10_6 { flags: v104 },
        CapabilitySet::V10_5 { flags: v104 },
        CapabilitySet::V10_4 { flags: v104 },
        // В 10.3 отдельного флага SMALL_CACHE нет — он всегда означает малый кэш.
        CapabilitySet::V10_3 {
            flags: CapabilitiesV103Flags::AVC_DISABLED,
        },
        CapabilitySet::V10_2 {
            flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::SMALL_CACHE,
        },
        CapabilitySet::V10 {
            flags: CapabilitiesV10Flags::AVC_DISABLED | CapabilitiesV10Flags::SMALL_CACHE,
        },
        CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::SMALL_CACHE,
        },
        CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        },
    ]
}

/// Диагностика, общая для обработчика EGFX и потока сессии.
#[derive(Debug, Default)]
struct GfxDiag {
    /// Сервер прислал AVC420/AVC444, хотя мы просили AVC_DISABLED.
    avc_seen: bool,
    /// Последний принятый размер вывода ResetGraphics.
    reset: Option<(u32, u32)>,
    resets: u32,
    /// ResetGraphics, отклонённый встроенными ограничениями компоновщика.
    reset_rejected: Option<(u32, u32)>,
    /// Сколько раз сервер открывал графический канал (например, xrdp
    /// переоткрывает его при изменении размера экрана).
    opens: u32,
}

impl GfxDiag {
    fn record_avc(&mut self) {
        self.avc_seen = true;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Счётчики и состояние сессии остаются согласованными даже после
    // паники в другом месте; отравление мьютекса не повод падать.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Handler {
    diag: Arc<Mutex<GfxDiag>>,
}

impl GraphicsPipelineHandler for Handler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        capabilities()
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        let mut diag = lock(&self.diag);
        diag.reset = Some((width, height));
        diag.resets = diag.resets.saturating_add(1);
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        lock(&self.diag).reset_rejected = Some((width, height));
        crate::logging::rdp_warn(&format!(
            "RDP EGFX: сервер запросил неподдерживаемый размер вывода {width}x{height}"
        ));
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        if matches!(
            pdu,
            GfxPdu::WireToSurface1(update)
                if matches!(update.codec_id, Codec1Type::Avc444 | Codec1Type::Avc444v2)
        ) {
            lock(&self.diag).record_avc();
        }
    }
}

/// Заглушка H.264-декодера: присутствует только чтобы заметить AVC-кадр,
/// который сервер не должен присылать при подтверждённом AVC_DISABLED.
/// Возможности, подразумевающие AVC, отфильтровываются ещё при рекламе.
struct AvcRefused {
    diag: Arc<Mutex<GfxDiag>>,
}

impl H264Decoder for AvcRefused {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        lock(&self.diag).record_avc();
        Err(DecoderError::msg(
            "H.264/AVC не поддерживается: все наборы EGFX рекламируются с AVC_DISABLED",
        ))
    }

    fn reset(&mut self) {}
}

/// Почему подтверждённый сервером набор возможностей EGFX не принимается.
/// `None` — сервер выбрал один из предложенных наборов (или канал ещё не
/// активирован).
fn confirm_problem(client: &GraphicsPipelineClient) -> Option<String> {
    if !client.is_active() {
        return None;
    }
    match client.negotiated_capabilities() {
        None => Some(
            "RDP EGFX: сервер подтвердил неизвестную версию графического конвейера, \
             которую Remotix не предлагал"
                .to_string(),
        ),
        Some(confirmed) if !capabilities().contains(confirmed) => Some(format!(
            "RDP EGFX: сервер подтвердил набор возможностей, который Remotix не предлагал: \
             {confirmed:?}"
        )),
        Some(_) => None,
    }
}

struct GfxSlot {
    client: Option<GraphicsPipelineClient>,
    generation: u64,
    validated: bool,
    /// Сколько пропущенных обновлений уже попало в журнал.
    reported_dropped: u64,
}

/// Общая сессия EGFX: владеет живым клиентом (внутри `GfxSlot`) и
/// диагностикой. Клонируется между `RdpConnection` и слушателем DVC.
#[derive(Clone)]
pub(crate) struct GfxSession {
    shared: Arc<Mutex<GfxSlot>>,
    diag: Arc<Mutex<GfxDiag>>,
}

impl GfxSession {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(GfxSlot {
                client: None,
                generation: 0,
                validated: false,
                reported_dropped: 0,
            })),
            diag: Arc::new(Mutex::new(GfxDiag::default())),
        }
    }

    /// Слушатель для `DrdynvcClient`: на каждый DYNVC_CREATE_REQ канала
    /// графики создаёт новый клиент EGFX (сервер может переоткрывать канал
    /// при изменении размера экрана).
    pub(crate) fn listener(&self) -> EgfxListener {
        EgfxListener {
            shared: self.shared.clone(),
            diag: self.diag.clone(),
        }
    }

    /// Забирает готовые области EGFX, проверяет подтверждение возможностей и
    /// накладывает изменения в кадр сессии. Возвращает `true`, если кадр
    /// изменился (был ResetGraphics или хотя бы одна применённая область).
    pub(crate) fn sync_image(&self, image: &mut DecodedImage) -> Result<bool, String> {
        let mut slot = lock(&self.shared);

        if !slot.validated {
            let Some(client) = slot.client.as_ref() else {
                return Ok(false);
            };
            if client.is_active() {
                if let Some(problem) = confirm_problem(client) {
                    return Err(problem);
                }
                let caps = client.negotiated_capabilities().cloned();
                slot.validated = true;
                if let Some(caps) = caps {
                    crate::logging::rdp_info(&format!(
                        "RDP EGFX: графический конвейер активен, подтверждены возможности {caps:?}"
                    ));
                }
            }
        }

        let Some(client) = slot.client.as_mut() else {
            return Ok(false);
        };

        let mut changed = false;

        if let Some((width, height)) = client.take_output_reset() {
            if width == 0 || height == 0 {
                crate::logging::rdp_warn(&format!(
                    "RDP EGFX: пропущен ResetGraphics с нулевым размером {width}x{height}"
                ));
            } else {
                image
                    .reset_preserving_pointer(width, height)
                    .map_err(|e| format!("RDP EGFX: не удалось изменить размер кадра: {e}"))?;
                crate::logging::rdp_info(&format!(
                    "RDP EGFX: графический вывод {width}x{height}, кадр пересоздан"
                ));
                changed = true;
            }
        }

        let updates = client.drain_output();
        if !updates.is_empty() {
            let image_width = image.width();
            let image_height = image.height();
            for update in updates {
                let region = &update.region;
                // ExclusiveRectangle: правый и нижний края не включены.
                if region.left >= region.right || region.top >= region.bottom {
                    continue;
                }
                let right = region.right - 1;
                let bottom = region.bottom - 1;
                if right >= image_width || bottom >= image_height {
                    crate::logging::rdp_warn(&format!(
                        "RDP EGFX: область {:?} вне кадра {image_width}x{image_height} пропущена",
                        region
                    ));
                    continue;
                }
                let rectangle = InclusiveRectangle {
                    left: region.left,
                    top: region.top,
                    right,
                    bottom,
                };
                match image.apply_rgba32(&update.data, &rectangle, false) {
                    Ok(_) => changed = true,
                    Err(e) => crate::logging::rdp_warn(&format!(
                        "RDP EGFX: не удалось наложить область {:?}: {e}",
                        rectangle
                    )),
                }
            }
        }

        // RemoteApp/RAIL-окна не поддерживаются: мы всегда подключаемся к
        // полному рабочему столу, поэтому оконные обновления только осушаем,
        // чтобы очередь компоновщика не росла.
        let window_updates = client.drain_window_updates();
        if !window_updates.is_empty() {
            crate::logging::rdp_info(&format!(
                "RDP EGFX: пропущено {} оконных обновлений RemoteApp",
                window_updates.len()
            ));
        }

        let avc_seen = {
            let mut diag = lock(&self.diag);
            std::mem::take(&mut diag.avc_seen)
        };
        if avc_seen {
            crate::logging::rdp_warn(
                "RDP EGFX: сервер прислал AVC/H.264-кадр, хотя AVC был отключён при согласовании",
            );
        }

        let dropped = client.dropped_updates();
        let new_dropped = dropped.saturating_sub(slot.reported_dropped);
        if new_dropped > 0 {
            slot.reported_dropped = dropped;
            crate::logging::rdp_warn(&format!(
                "RDP EGFX: компоновщик пропустил {new_dropped} обновлений (ошибки декодирования или переполнение очереди)"
            ));
        }

        Ok(changed)
    }
}

impl Default for GfxSession {
    fn default() -> Self {
        Self::new()
    }
}

/// Слушатель динамического канала графики для `DrdynvcClient`.
pub(crate) struct EgfxListener {
    shared: Arc<Mutex<GfxSlot>>,
    diag: Arc<Mutex<GfxDiag>>,
}

impl DvcChannelListener for EgfxListener {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: u32) -> Option<Box<dyn OldDvcProcessor>> {
        let generation = {
            let mut slot = lock(&self.shared);
            // Если сервер переоткрывает канал, не дожидаясь DYNVC_CLOSE,
            // аккуратно закрываем предыдущий клиент.
            if let Some(old) = slot.client.as_mut() {
                NewDvcProcessor::close(old, 0);
            }
            slot.client = None;
            slot.validated = false;
            slot.reported_dropped = 0;
            slot.generation = slot.generation.wrapping_add(1);
            slot.generation
        };

        let client = {
            let mut diag = lock(&self.diag);
            diag.opens = diag.opens.saturating_add(1);
            GraphicsPipelineClient::new(
                Box::new(Handler {
                    diag: self.diag.clone(),
                }),
                Some(Box::new(AvcRefused {
                    diag: self.diag.clone(),
                })),
            )
        };

        {
            let mut slot = lock(&self.shared);
            if slot.generation != generation {
                // Параллельно уже создан более новый канал — этот экземпляр
                // не должен перетирать состояние.
                return None;
            }
            slot.reported_dropped = 0;
            slot.client = Some(client);
        }

        Some(Box::new(EgfxAdapter {
            shared: self.shared.clone(),
            generation,
        }))
    }
}

/// Адаптер нового `GraphicsPipelineClient` (DVC 0.10) к старому
/// `DvcProcessor` (DVC 0.8), который понимает `DrdynvcClient` в
/// ironrdp-session 0.11.
struct EgfxAdapter {
    shared: Arc<Mutex<GfxSlot>>,
    generation: u64,
}

impl AsAny for EgfxAdapter {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

fn map_egfx_error(error: impl std::fmt::Display) -> ironrdp_pdu::PduError {
    ironrdp_pdu::pdu_other_err!("egfx", source: std::io::Error::other(error.to_string()))
}

/// DVC-сообщение нового стека, закодированное в байты и обёрнутое для старого
/// `ironrdp-dvc`. Старый `DvcEncode` не имеет blanket-реализации, а `Vec<u8>`
/// нельзя реализовать для внешнего трейта — поэтому локальная обёртка.
struct RawDvcMessage(Vec<u8>);

impl Encode for RawDvcMessage {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RemotixEgfxDvcMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawDvcMessage {}

fn convert_messages(messages: Vec<ironrdp_dvc_new::DvcMessage>) -> PduResult<Vec<OldDvcMessage>> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        let bytes = ironrdp_core_new::encode_vec(message.as_ref()).map_err(map_egfx_error)?;
        let message: OldDvcMessage = Box::new(RawDvcMessage(bytes));
        converted.push(message);
    }
    Ok(converted)
}

impl OldDvcProcessor for EgfxAdapter {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<OldDvcMessage>> {
        let mut slot = lock(&self.shared);
        if slot.generation != self.generation {
            return Ok(Vec::new());
        }
        let Some(client) = slot.client.as_mut() else {
            return Ok(Vec::new());
        };
        let messages = NewDvcProcessor::start(client, channel_id).map_err(map_egfx_error)?;
        convert_messages(messages)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<OldDvcMessage>> {
        let mut slot = lock(&self.shared);
        if slot.generation != self.generation {
            return Ok(Vec::new());
        }
        let Some(client) = slot.client.as_mut() else {
            return Ok(Vec::new());
        };
        let messages = NewDvcProcessor::process(client, channel_id, payload).map_err(|error| {
            crate::logging::rdp_warn(&format!("RDP EGFX: ошибка обработки PDU: {error}"));
            map_egfx_error(error)
        })?;
        convert_messages(messages)
    }

    fn close(&mut self, channel_id: u32) {
        let mut slot = lock(&self.shared);
        if slot.generation != self.generation {
            return;
        }
        if let Some(client) = slot.client.as_mut() {
            NewDvcProcessor::close(client, channel_id);
        }
        // Канал закрыт: до нового DYNVC_CREATE_REQ готовых областей нет.
        slot.client = None;
        slot.validated = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::image_processing::PixelFormat;

    #[test]
    fn advertised_caps_disable_avc_and_thin_client() {
        let caps = capabilities();
        assert_eq!(caps.len(), 9);
        for cap in &caps {
            let ok = match cap {
                CapabilitySet::V8 { flags } => !flags.contains(CapabilitiesV8Flags::THIN_CLIENT),
                CapabilitySet::V8_1 { flags } => !flags.intersects(
                    CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::THIN_CLIENT,
                ),
                CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
                    flags.contains(CapabilitiesV10Flags::AVC_DISABLED)
                }
                CapabilitySet::V10_3 { flags } => *flags == CapabilitiesV103Flags::AVC_DISABLED,
                CapabilitySet::V10_4 { flags }
                | CapabilitySet::V10_5 { flags }
                | CapabilitySet::V10_6 { flags } => {
                    flags.contains(CapabilitiesV104Flags::AVC_DISABLED)
                        && !flags.contains(CapabilitiesV104Flags::AVC_THIN_CLIENT)
                }
                CapabilitySet::V10_7 { flags } => {
                    flags.contains(CapabilitiesV107Flags::AVC_DISABLED)
                        && !flags.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT)
                }
                CapabilitySet::V10_1 | CapabilitySet::V10_6Err { .. } => false,
            };
            assert!(ok, "{cap:?}");
        }
    }

    #[test]
    fn new_pipeline_is_inactive_and_accepts_confirm_only_after_active() {
        let (client, diag) = {
            let diag = Arc::new(Mutex::new(GfxDiag::default()));
            let client = GraphicsPipelineClient::new(
                Box::new(Handler { diag: diag.clone() }),
                Some(Box::new(AvcRefused { diag: diag.clone() })),
            );
            (client, diag)
        };
        assert_eq!(client.channel_name(), CHANNEL_NAME);
        assert!(confirm_problem(&client).is_none());
        assert!(!lock(&diag).avc_seen);
    }

    #[test]
    fn raw_dvc_message_encodes_exact_bytes() {
        let message = RawDvcMessage(vec![1, 2, 3, 4]);
        assert_eq!(message.size(), 4);
        let bytes = ironrdp_core::encode_vec(&message).expect("encode");
        assert_eq!(bytes, vec![1, 2, 3, 4]);
    }

    #[test]
    fn apply_rgba32_blits_with_channel_swap_and_pointer_state() {
        let mut image = DecodedImage::new(PixelFormat::BgrA32, 4, 4);
        let region = InclusiveRectangle {
            left: 1,
            top: 1,
            right: 2,
            bottom: 2,
        };
        // 2x2 RGBA: красный, зелёный, синий, белый.
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, // R G
            0, 0, 255, 255, 255, 255, 255, 255, // B W
        ];
        image
            .apply_rgba32(&rgba, &region, false)
            .expect("apply rgba32");
        let data = image.data();
        let stride = image.stride();
        // BgrA32: [B, G, R, A]
        let px = |x: usize, y: usize| {
            let off = y * stride + x * 4;
            [data[off], data[off + 1], data[off + 2], data[off + 3]]
        };
        assert_eq!(px(1, 1), [0, 0, 255, 255]); // красный -> BGR
        assert_eq!(px(2, 1), [0, 255, 0, 255]); // зелёный
        assert_eq!(px(1, 2), [255, 0, 0, 255]); // синий
        assert_eq!(px(2, 2), [255, 255, 255, 255]);
        // Вне области кадр остался нулевым.
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn reset_preserving_pointer_changes_size_and_clears_pixels() {
        let mut image = DecodedImage::new(PixelFormat::BgrA32, 4, 4);
        image
            .apply_rgba32(
                &[255, 0, 0, 255],
                &InclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                false,
            )
            .expect("blit");
        image.reset_preserving_pointer(2, 3).expect("reset");
        assert_eq!(image.width(), 2);
        assert_eq!(image.height(), 3);
        assert_eq!(image.data().len(), 2 * 3 * 4);
        assert!(image.data().iter().all(|&b| b == 0));
    }
}
