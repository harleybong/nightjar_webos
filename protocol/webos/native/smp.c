/* SS4S Starfish video-only adapter. SDL continues to handle audio on webOS 4. */
#include <dlfcn.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

#include <ss4s/modapi.h>

struct nightjar_smp {
    SS4S_PlayerContext *player;
    SS4S_VideoInstance *video;
};

static SS4S_Module module;
static SS4S_VideoCodec supported_codecs;
static _Atomic uint32_t frame_latency_us;

extern void nightjar_smp_log(const char *tag, const char *message);

static void log_message(SS4S_LogLevel level, const char *tag, const char *fmt, ...) {
    if (level > SS4S_LogLevelInfo) {
        return;
    }
    char message[512];
    va_list args;
    va_start(args, fmt);
    vsnprintf(message, sizeof(message), fmt, args);
    va_end(args);
    nightjar_smp_log(tag, message);
}

/* Starfish reports presentation asynchronously. Nightjar times the hand-off separately. */
static void report_frame(SS4S_Player *player, uint32_t latency_us) {
    (void) player;
    // Drop invalid samples when the firmware resets its presentation clock.
    if (latency_us > 0 && latency_us < 5000000) {
        atomic_store_explicit(&frame_latency_us, latency_us, memory_order_relaxed);
    }
}

static const SS4S_LibraryContext context = {
    .Log = log_message,
    .VideoStats = { .ReportFrame = report_frame },
};

/* Called once by Rust before offering HEVC. Keep a successful module loaded for the process. */
const char *nightjar_smp_load(const char *path) {
    void *lib = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!lib) {
        return dlerror();
    }
    SS4S_ModuleOpenFunction *open_module = dlsym(lib, "SS4S_ModuleOpen_SMP_WEBOS4");
    SS4S_ModuleCheckFunction *check = dlsym(lib, "SS4S_ModuleCheck_SMP_WEBOS4");
    SS4S_VideoCapabilities caps = {0};
    if (!open_module || !check || !(check(SS4S_MODULE_CHECK_VIDEO) & SS4S_MODULE_CHECK_VIDEO) ||
        !open_module(&module, &context) || !module.PlayerDriver || !module.VideoDriver ||
        !module.PlayerDriver->Create || !module.PlayerDriver->Destroy ||
        !module.VideoDriver->Open || !module.VideoDriver->Feed || !module.VideoDriver->Close ||
        !module.VideoDriver->GetCapabilities || !module.VideoDriver->GetCapabilities(&caps) ||
        !(caps.codecs & (SS4S_VIDEO_H264 | SS4S_VIDEO_H265))) {
        dlclose(lib);
        return "Starfish does not expose AVC or HEVC to this app.";
    }
    supported_codecs = caps.codecs;
    return NULL;
}

bool nightjar_smp_supports(SS4S_VideoCodec codec) {
    return (codec == SS4S_VIDEO_H264 || codec == SS4S_VIDEO_H265) && (supported_codecs & codec);
}

uint32_t nightjar_smp_take_latency(void) {
    return atomic_exchange_explicit(&frame_latency_us, 0, memory_order_relaxed);
}

struct nightjar_smp *nightjar_smp_open(SS4S_VideoCodec codec, int width, int height, int fps) {
    if (!nightjar_smp_supports(codec)) {
        return NULL;
    }
    atomic_store_explicit(&frame_latency_us, 0, memory_order_relaxed);
    struct nightjar_smp *session = calloc(1, sizeof(*session));
    if (!session) {
        return NULL;
    }
    session->player = module.PlayerDriver->Create(NULL);
    if (!session->player) {
        free(session);
        return NULL;
    }
    if (module.PlayerDriver->SetWaitAudioVideoReady) {
        module.PlayerDriver->SetWaitAudioVideoReady(session->player, false);
    }
    const SS4S_VideoInfo info = {
        .codec = codec,
        .width = width,
        .height = height,
        .frameRateNumerator = fps,
        .frameRateDenominator = 1,
    };
    const SS4S_VideoExtraInfo extra = { .viewportWidth = 1920, .viewportHeight = 1080 };
    if (module.VideoDriver->Open(&info, &extra, &session->video, session->player) != SS4S_VIDEO_OPEN_OK) {
        module.PlayerDriver->Destroy(session->player);
        free(session);
        return NULL;
    }
    return session;
}

int nightjar_smp_feed(struct nightjar_smp *session, const unsigned char *data, size_t len, bool keyframe) {
    SS4S_VideoFeedFlags flags = SS4S_VIDEO_FEED_DATA_FRAME_START | SS4S_VIDEO_FEED_DATA_FRAME_END;
    if (keyframe) {
        flags |= SS4S_VIDEO_FEED_DATA_KEYFRAME;
    }
    return module.VideoDriver->Feed(session->video, data, len, flags);
}

void nightjar_smp_close(struct nightjar_smp *session) {
    module.VideoDriver->Close(session->video);
    module.PlayerDriver->Destroy(session->player);
    free(session);
}
