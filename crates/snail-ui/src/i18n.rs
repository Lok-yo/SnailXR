//! Menu strings in English (default, D7) and Spanish.
//!
//! Every [`TextId`] is declared once with both translations, so a missing
//! translation does not compile; tests check that no string is empty and that
//! the embedded fonts have every character.

/// Menu language.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Language {
    #[default]
    English,
    Spanish,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::English, Self::Spanish];

    /// ISO 639-1 code used in `snailxr_settings.conf` (`language=`).
    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Spanish => "es",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|language| language.code() == code)
    }

    /// The language's own name, shown untranslated in the selector.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Spanish => "Español",
        }
    }
}

macro_rules! texts {
    ($($id:ident => $en:literal, $es:literal;)*) => {
        /// Identifier of a translatable menu string.
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub enum TextId {
            $($id,)*
        }

        impl TextId {
            /// Every string, for coverage tests and tooling.
            pub const ALL: &'static [Self] = &[$(Self::$id,)*];

            /// Text in `language`.
            pub const fn text(self, language: Language) -> &'static str {
                match language {
                    Language::English => match self { $(Self::$id => $en,)* },
                    Language::Spanish => match self { $(Self::$id => $es,)* },
                }
            }
        }
    };
}

texts! {
    // Shell
    AppTitle => "SnailXR", "SnailXR";
    Close => "Close", "Cerrar";
    Back => "Back", "Atrás";
    Apply => "Apply", "Aplicar";
    Cancel => "Cancel", "Cancelar";
    On => "On", "Sí";
    Off => "Off", "No";
    Auto => "Auto", "Auto";
    HoldBToOpen => "Hold B for 3 s to open this menu", "Mantén B 3 s para abrir este menú";
    HoldBToToggle => "Hold B to open or close this menu", "Mantén B para abrir o cerrar este menú";

    // Tabs
    TabConnect => "Connect", "Conectar";
    TabStream => "Stream", "Stream";
    TabAudio => "Audio", "Audio";
    TabDisplay => "Display", "Pantalla";
    TabDesktop => "Desktop", "Escritorio";
    TabStats => "Stats", "Estadísticas";
    TabConnection => "Connection", "Conexión";
    TabGeneral => "General", "General";
    // Drops of the «Rocío» menu (BUB-6); Desktop and Audio reuse their tabs.
    DropPc => "PC", "PC";
    DropImage => "Image", "Imagen";
    DropPulse => "Pulse", "Pulso";
    DropSettings => "Settings", "Ajustes";

    // Connect
    PcsOnNetwork => "PCs on your network", "PCs en tu red";
    NoPcsFound => "No PCs found yet. Start snail-server on your PC.", "Aún no hay PCs. Inicia snail-server en tu PC.";
    ManualIp => "Manual IP", "IP manual";
    Connect => "Connect", "Conectar";
    Disconnect => "Disconnect", "Desconectar";
    LastServer => "Last server", "Último servidor";
    AutoConnect => "Connect at startup", "Conectar al iniciar";
    PairingTitle => "Pair with this PC", "Emparejar con este PC";
    PairingHint => "Enter the 4-digit code shown on the PC", "Escribe el código de 4 dígitos que muestra el PC";

    // Connection states
    StateSearching => "Searching…", "Buscando…";
    StateConnecting => "Connecting…", "Conectando…";
    StateSyncingClock => "Syncing clock…", "Sincronizando reloj…";
    StateWaitingForStream => "Connected. Waiting for the PC to start a stream", "Conectado. Esperando a que el PC inicie el stream";
    StateWaitingShort => "Waiting for the PC's stream", "Esperando el stream del PC";
    StateStreaming => "Streaming", "Transmitiendo";
    StateCannotConnect => "Can't reach the PC", "No se puede conectar con el PC";
    StateRetrying => "Retrying…", "Reintentando…";
    StateStopped => "Disconnected", "Desconectado";
    NoServerConfigured => "No PC configured yet", "Aún no hay un PC configurado";
    NoServerHint => "Choose your PC from the list on Connect, or type its IP with Manual IP.", "Elige tu PC en la lista de Conectar, o escribe su IP con IP manual.";
    NotConnected => "Not connected", "Sin conexión";
    CurrentPc => "Current PC", "PC actual";
    Attempt => "Attempt", "Intento";
    ServerBusy => "In use by another headset", "En uso por otro visor";
    ServerIncompatible => "Incompatible version", "Versión incompatible";
    // PC and Pulse screens of the lens (HUD-6)
    PcConnectedShort => "Connected", "Conectado";
    PcAvailable => "Available", "Disponible";
    ServerBusyShort => "In use", "En uso";
    NoPc => "No PC", "Ningún PC";
    PickAPc => "Pick one on the right", "Elige uno a la derecha";
    PulseWaitsForVideo => "Pulse starts with the first picture from the PC.", "El pulso empieza con la primera imagen del PC.";
    EnterIp => "Type the PC's IP address", "Escribe la IP del PC";
    InvalidIp => "That is not a valid IPv4 address.", "No es una dirección IPv4 válida.";
    SettingsUnreadable => "snailxr_settings.conf could not be read, so defaults are in use and changes here are not saved.", "No se pudo leer snailxr_settings.conf: se usan los valores por defecto y los cambios de aquí no se guardan.";
    Protocol => "Protocol", "Protocolo";
    StateCompatibilityMode => "Compatibility mode: update SnailXR on the PC for all features", "Modo compatibilidad: actualiza SnailXR en el PC para tener todas las funciones";

    // Connection issues
    IssueServerNotRunning => "The PC refused the connection. Is snail-server running?", "El PC rechazó la conexión. ¿Está corriendo snail-server?";
    IssueServerUnreachable => "The PC does not answer. Check its IP and that both devices are on the same network.", "El PC no responde. Revisa su IP y que ambos estén en la misma red.";
    IssueServerNotResponding => "The PC accepted the connection but did not finish the handshake.", "El PC aceptó la conexión pero no completó el saludo.";
    IssueProtocolUnsupported => "This PC uses an incompatible SnailXR version. Update the PC or the headset app.", "Este PC usa una versión de SnailXR incompatible. Actualiza el PC o la app del visor.";
    IssueConnectionLost => "Lost the connection to the PC.", "Se perdió la conexión con el PC.";
    IssueServerClosedSession => "The PC closed the session.", "El PC cerró la sesión.";

    // Stream
    QualityPreset => "Quality preset", "Calidad";
    PresetLow => "Low", "Baja";
    PresetMedium => "Medium", "Media";
    PresetHigh => "High", "Alta";
    PresetUltra => "Ultra", "Ultra";
    PresetCustom => "Custom", "Personalizada";
    ResolutionPerEye => "Resolution per eye", "Resolución por ojo";
    PerEye => "per eye", "por ojo";
    OnServerRestart => "On server restart", "Al reiniciar el servidor";
    OnReopen => "On reopen", "Al reabrir";
    WhatYouHear => "What you hear", "Lo que oyes";
    WhatYouSay => "What you say", "Lo que dices";
    RenderScale => "Render scale", "Escala de render";
    RefreshRate => "Refresh rate", "Frecuencia";
    Bitrate => "Bitrate", "Bitrate";
    AdaptiveBitrate => "Adaptive bitrate", "Bitrate adaptativo";
    DynamicResolution => "Dynamic resolution", "Resolución dinámica";
    AutoDrs => "Auto-DRS", "Auto-DRS";
    AutoDrsMayLowerQuality => "Auto-DRS on: may lower quality", "Auto-DRS activo: puede bajar calidad";
    Codec => "Codec", "Códec";
    Resampling => "Resampling", "Reescalado";
    Audio => "Audio", "Audio";
    AudioVolume => "Audio volume", "Volumen de audio";
    Microphone => "Microphone", "Micrófono";
    MicGain => "Microphone gain", "Ganancia de micrófono";
    AudioUnavailable => "This PC does not expose audio settings. Update snail-server on the PC.", "Este PC no expone ajustes de audio. Actualiza snail-server en el PC.";
    ErrorCorrection => "Error correction (FEC)", "Corrección de errores (FEC)";
    RestartsStream => "Restarts the stream", "Reinicia el stream";
    NotSupportedByPc => "Not supported by this PC", "Este PC no lo admite";
    Applying => "Applying…", "Aplicando…";
    Applied => "Applied", "Aplicado";
    ChangeRejected => "The PC rejected the change.", "El PC rechazó el cambio.";
    ChangeStale => "The PC's settings changed meanwhile. Try again.", "Los ajustes del PC cambiaron mientras tanto. Inténtalo de nuevo.";
    AppliesNextServerStart => "Applies when snail-server restarts", "Se aplica al reiniciar snail-server";
    AppliesNextAppStart => "Applies the next time SnailXR starts", "Se aplica la próxima vez que abras SnailXR";
    ConnectToChangeSettings => "Connect to a PC to change these settings.", "Conéctate a un PC para cambiar estos ajustes.";
    PcTooOldForSettings => "This PC's SnailXR cannot change settings from the headset. Update it on the PC.", "El SnailXR de este PC no permite cambiar ajustes desde el visor. Actualízalo en el PC.";
    LoadingSettings => "Reading the PC's settings…", "Leyendo los ajustes del PC…";

    // Display
    Optics => "Optics", "Óptica";
    OpticsNominal => "Nominal", "Nominal";
    OpticsHeadset => "Headset", "Visor";
    StatsOverlay => "Stats overlay", "Estadísticas en pantalla";
    StatsCompact => "Compact", "Compactas";
    StatsFull => "Full", "Completas";
    RefreshUnavailable => "This headset does not report its refresh rates.", "Este visor no informa de sus frecuencias.";
    DesktopVideo => "Desktop video", "Vídeo del escritorio";
    DesktopResolution => "Desktop resolution", "Resolución del escritorio";
    DesktopResolutionNative => "Native", "Nativa";
    DesktopBitrate => "Desktop bitrate", "Bitrate del escritorio";
    DesktopVideoHint => "Lower values use less network; the PC monitor keeps its resolution.", "Valores más bajos usan menos red; el monitor del PC no cambia su resolución.";

    // Desktop
    Source => "Source", "Fuente";
    Monitor => "Monitor", "Monitor";
    Window => "Window", "Ventana";
    WindowMustBeVisible => "The window must be visible on its monitor to be captured.", "La ventana debe estar visible en su monitor para capturarla.";
    ScreenSize => "Size", "Tamaño";
    Distance => "Distance", "Distancia";
    Curvature => "Curvature", "Curvatura";
    CaptureRate => "Capture rate", "Frecuencia de captura";
    ScrollSpeed => "Scroll speed", "Velocidad de scroll";
    DominantHand => "Dominant hand", "Mano dominante";
    HandLeft => "Left", "Izquierda";
    HandRight => "Right", "Derecha";

    // Stats
    Latency => "Latency", "Latencia";
    FrameRate => "Frame rate", "Imágenes por segundo";
    PacketLoss => "Packet loss", "Pérdida de paquetes";
    LateFrames => "Late frames", "Frames tardíos";
    RoundTrip => "Network round trip", "Ida y vuelta de red";
    NoVideoYet => "No video yet", "Aún no hay vídeo";
    // Pulso drops and wave (HUD-5)
    MsOfLatency => "ms of latency", "ms de latencia";
    FramesPerSecondShort => "fps", "fps";
    RoundTripShort => "round trip", "ida y vuelta";
    LateShort => "late", "tardíos";
    LastFortyFiveSeconds => "Last 45 s", "Últimos 45 s";
    VideoSize => "Video size (both eyes)", "Tamaño del vídeo (ambos ojos)";

    // Desktop
    DesktopUnavailable => "This PC does not stream its desktop", "Este PC no transmite su escritorio";
    DesktopUnavailableHint => "It needs snail-server serve and snail-capture", "Necesita snail-server serve y snail-capture";
    DesktopNoMonitors => "No monitor yet: is snail-capture running?", "Sin monitor: ¿está snail-capture en marcha?";
    DesktopVrRunning => "A VR app is running; the desktop returns when it closes", "Hay una app VR abierta; el escritorio vuelve al cerrarla";
    CurvedScreen => "Curved screen", "Pantalla curva";
    Recenter => "Recenter screen", "Recentrar pantalla";
    ToggleVrDesktop => "Toggle in-VR desktop overlay", "Mostrar u ocultar escritorio en VR";
    ToggleVirtualKeyboard => "Toggle virtual keyboard", "Mostrar u ocultar teclado virtual";

    // General
    Language => "Language", "Idioma";
    MenuHoldTime => "Menu hold time", "Tiempo para abrir el menú";
    Appearance => "Appearance", "Apariencia";
    WatchShow => "Controller watch", "Reloj del mando";
    WatchOnLook => "When I look", "Al mirarlo";
    WatchAlways => "Always", "Siempre";
    WatchNever => "Never", "Nunca";
    WatchHand => "Watch hand", "Mano del reloj";
    ClockFormat => "Hour format", "Formato de hora";
    WatchHandAndFormat => "Hand and hour format", "Mano y formato de hora";
    ReduceMotion => "Reduce motion", "Reducir movimiento";
    ReduceMotionHelp => "Drops stop floating and bouncing", "Las gotas dejan de flotar y rebotar";
    TabBrightness => "Brightness", "Brillo";
    ControllerSafeguards => "Protect controllers when out of view", "Proteger mandos al perderlos de vista";
    ControllerSafeguardsHelp => "The hand stays put instead of flying off", "La mano se queda quieta en vez de salir volando";

    // «Streamers» bubble (RFC-0010)
    Streamers => "Streamers", "Streamers";
    ClipsTitle => "Save clips", "Guardar clips";
    ClipsHint => "Keeps the last moments of play in the PC's memory", "Guarda en la memoria del PC los últimos momentos de juego";
    ClipLength => "Clip length", "Duración del clip";
    ClipRecommended => "recommended", "recomendado";
    ClipRam => "PC memory", "Memoria del PC";
    ClipFolder => "~/Videos/SnailXR", "~/Vídeos/SnailXR";
    SaveClip => "Save clip", "Guardar clip";
    ClipShort => "Clip", "Clip";
    ClipSaving => "Saving…", "Guardando…";
    ClipSaved => "Saved", "Guardado";
    ClipFailed => "Could not save (see the PC)", "No se pudo guardar (mira el PC)";
    ClipEmpty => "Nothing recorded yet", "Aún no hay nada grabado";
    ClipBusy => "Still saving the previous clip", "Aún se guarda el clip anterior";
    ClipsOffStatus => "Clips are off", "Clips desactivados";
    ClipRecording => "Recording", "Grabando";
    ClipPaused => "Paused (no game image)", "En pausa (sin imagen del juego)";
    ClipQuality => "Quality", "Calidad";
    QualityNormal => "Normal", "Normal";
    QualityHigh => "High", "Alta";
    QualityMax => "Max", "Máx";
    ClipCodec => "Codec", "Codec";
    ClipMic => "Include my voice", "Incluir mi voz";
    MirrorTitle => "OBS mirror", "Espejo para OBS";
    MirrorWaiting => "Waiting for OBS", "Esperando a OBS";
    MirrorConnected => "OBS connected", "OBS conectado";
    MirrorOffStatus => "Only OBS can see it. Off.", "Solo OBS lo ve. Desactivado.";
    SpectatorResolution => "Resolution", "Resolución";
    SpectatorView => "View", "Vista";
    ViewEye => "Eye", "Ojo";
    MirrorHelp => "How do I add it to OBS?", "¿Cómo lo añado a OBS?";
    SpaceDragTitle => "Drag space", "Arrastrar espacio";
    SpaceDragHint => "Hold Menu and drag · double tap to reset", "Mantén Menú y arrastra · doble toque: volver";
    SpaceDragUnavailable => "Needs an updated PC server", "Requiere un servidor actualizado";
    MirrorHelpStep1 => "1. Install the plugin: tools/install_obs_plugin.sh", "1. Instala el plugin: tools/install_obs_plugin.sh";
    MirrorHelpStep2 => "2. In OBS: Sources, +, SnailXR (VR view)", "2. En OBS: Fuentes, +, SnailXR (vista VR)";
    MirrorHelpStep3 => "3. Turn the mirror on here", "3. Activa el espejo aquí";
    Unavailable => "not available", "no disponible";
    VrBrightness => "VR brightness", "Brillo de VR";
    VrBrightnessHelp => "World, monitor and keyboard", "Mundo, monitor y teclado";
    BrightnessKeepsMenu => "This menu and the watch keep their brightness, so you can always raise it again.", "Este menú y el reloj no se oscurecen, así que siempre puedes volver a subirlo.";
    ResetBrightness => "Reset", "Restablecer";
    Version => "Version", "Versión";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::{Fonts, Weight};

    #[test]
    fn every_text_is_present_and_trimmed() {
        for id in TextId::ALL {
            for language in Language::ALL {
                let text = id.text(language);
                assert!(!text.is_empty(), "{id:?} {language:?}");
                assert_eq!(text, text.trim(), "{id:?} {language:?}");
            }
        }
    }

    #[test]
    fn every_character_exists_in_both_fonts() {
        let fonts = Fonts::embedded().unwrap();
        for weight in [Weight::Medium, Weight::Bold] {
            for id in TextId::ALL {
                for language in Language::ALL {
                    let text = id.text(language);
                    assert!(fonts.covers(weight, text), "{id:?} {language:?}: {text}");
                }
            }
            for language in Language::ALL {
                assert!(fonts.covers(weight, language.native_name()));
            }
        }
    }

    #[test]
    fn spanish_is_actually_translated() {
        let identical = TextId::ALL
            .iter()
            .filter(|id| id.text(Language::English) == id.text(Language::Spanish))
            .count();
        // Brand names, codecs and loanwords ("Stream", "Bitrate"…) may match.
        assert!(identical * 5 < TextId::ALL.len(), "{identical} identical");
    }

    #[test]
    fn language_codes_round_trip() {
        for language in Language::ALL {
            assert_eq!(Language::from_code(language.code()), Some(language));
        }
        assert_eq!(Language::from_code("fr"), None);
        assert_eq!(Language::default(), Language::English);
    }
}
