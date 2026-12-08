pub const SCREEN_WIDTH: usize = 960;
pub const SCREEN_HEIGHT: usize = 376;
pub const FRAME_BYTES: usize = SCREEN_WIDTH * SCREEN_HEIGHT * 2; // 721,920 bytes RGB565 LE
pub const BLOCK_BYTES: usize = 47;
pub const NUM_BLOCKS: usize = FRAME_BYTES / BLOCK_BYTES; // 15,360

pub const USB_VID_STR: &str = "0416";
pub const USB_PID_STR: &str = "90A1";
pub const BAUD_RATE: u32 = 1_500_000;
pub const READ_TIMEOUT_MS: u32 = 500;
pub const WRITE_TIMEOUT_MS: u32 = 150;
pub const FULL_FRAME_DEADLINE_MS: u64 = 5_000;
pub const DIFF_FRAME_DEADLINE_MS: u64 = 2_000;
pub const RESUME_DELAY_MS: u64 = 1_800;

pub const DEFAULT_UDP_PORT: u16 = 47891;
pub const STDIN_TIMEOUT_MS: u64 = 80;
pub const STDIN_MAX_BYTES: usize = 65_536;
pub const EVENT_QUEUE_CAP: usize = 256;
pub const RENDER_DEBOUNCE_MS: u64 = 90;
pub const SYS_METRICS_INTERVAL_MS: u64 = 1_000;
pub const QUOTA_AGY_POLL_INTERVAL_MS: u64 = 180_000;
pub const QUOTA_AGY_EVENT_COOLDOWN_MS: u64 = 60_000;
pub const QUOTA_AGY_CMD_TIMEOUT_MS: u64 = 20_000;
pub const QUOTA_CODEX_POLL_INTERVAL_MS: u64 = 15_000;
pub const QUOTA_CODEX_EVENT_COOLDOWN_MS: u64 = 3_000;

pub const SINGLE_INSTANCE_MUTEX: &str = "Local\\AoostarAgentScreenMutex";

pub const REGULAR_FONTS: &[&str] = &[
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\segoeui.ttf",
];

pub const BOLD_FONTS: &[&str] = &[
    r"C:\Windows\Fonts\msyhbd.ttc",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\segoeuib.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
];
