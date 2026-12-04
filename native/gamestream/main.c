/* SPDX-License-Identifier: GPL-3.0-or-later
 * Serein's process adapter for the real Moonlight Streaming Core.
 * Pairing: Moonlight Embedded libgamestream (see upstream notices).
 * Decoding: FFmpeg, the same codec library used by Moonlight Qt.
 * No input callbacks, SDL window, recording, or second video encoder.
 */
#include <Limelight.h>
#include "client.h"
#include "errors.h"
#include "mkcert.h"
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libswscale/swscale.h>
#include <opus/opus_multistream.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <signal.h>
#include <poll.h>
#include <unistd.h>
#include <sys/stat.h>
#include <time.h>

#define MAX_FRAME (3840 * 2160 * 4)
#define MAX_ENCODED (6 * 1024 * 1024)
#define MAX_AUDIO (5760 * 2 * sizeof(float))
typedef struct { unsigned char *data; size_t size; char kind; } Message;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t available = PTHREAD_COND_INITIALIZER;
static Message latest_video, audio_queue[8];
static unsigned audio_head, audio_count;
static atomic_bool ended;
static atomic_int failure;
static atomic_bool terminated_called;
static volatile sig_atomic_t interrupted;
static atomic_uint_fast64_t encoded_bytes;
static uint64_t micros(void);
static int output;
static AVCodecContext *decoder;
static AVBufferRef *hw_device;
static enum AVPixelFormat hw_format = AV_PIX_FMT_NONE;
static struct SwsContext *scaler;
static OpusMSDecoder *opus;


static void be32(unsigned char *p, uint32_t v) {
  p[0] = v >> 24; p[1] = v >> 16; p[2] = v >> 8; p[3] = v;
}
static int write_all(const void *data, size_t length) {
  const unsigned char *p = data;
  while (length) { ssize_t n = write(output, p, length); if (n <= 0) return -1; p += n; length -= n; }
  return 0;
}
static int record(char kind, const void *data, uint32_t size) {
  unsigned char header[5]; header[0] = kind; be32(header + 1, size);
  return write_all(header, sizeof(header)) || write_all(data, size);
}
static int error(const char *message) { record('E', message, strlen(message)); return 1; }
static void enqueue(Message message) {
  pthread_mutex_lock(&lock);
  if (message.kind == 'V') {
    free(latest_video.data); latest_video = message;
  } else if (audio_count < 8) {
    audio_queue[(audio_head + audio_count++) % 8] = message;
  } else free(message.data);
  pthread_cond_signal(&available);
  pthread_mutex_unlock(&lock);
}
static void *writer(void *unused) {
  (void)unused;
  uint64_t stats_at = micros(), stats_bytes = 0;
  while (!atomic_load(&ended)) {
    pthread_mutex_lock(&lock);
    while (!audio_count && !latest_video.data && !atomic_load(&ended)) pthread_cond_wait(&available, &lock);
    Message message = {0};
    if (audio_count) { message = audio_queue[audio_head]; audio_head = (audio_head + 1) % 8; audio_count--; }
    else { message = latest_video; latest_video = (Message){0}; }
    pthread_mutex_unlock(&lock);
    if (message.data) {
      int failed = record(message.kind, message.data, message.size);
      free(message.data);
      if (failed) { atomic_store(&ended, true); break; }
      uint64_t now = micros();
      if (now - stats_at >= 1000000) {
        uint64_t bytes = atomic_load(&encoded_bytes);
        uint32_t rtt = 0, variance = 0; LiGetEstimatedRttInfo(&rtt, &variance);
        unsigned char stats[8];
        be32(stats, (uint32_t)((bytes - stats_bytes) * 8000 / (now - stats_at)));
        be32(stats + 4, rtt);
        if (record('T', stats, sizeof(stats))) { atomic_store(&ended, true); break; }
        stats_at = now; stats_bytes = bytes;
      }
    }
  }
  return NULL;
}
static enum AVPixelFormat select_format(AVCodecContext *ctx, const enum AVPixelFormat *formats) {
  (void)ctx;
  for (const enum AVPixelFormat *p = formats; *p != AV_PIX_FMT_NONE; p++) if (*p == hw_format) return *p;
  return AV_PIX_FMT_NONE;
}
static void cleanup_video(void) {
  avcodec_free_context(&decoder); av_buffer_unref(&hw_device); sws_freeContext(scaler); scaler = NULL;
}
static int setup_video(int format, int width, int height, int fps, void *context, int flags) {
  (void)fps; (void)context; (void)flags;
  if (width <= 0 || width > 3840 || height <= 0 || height > 2160) return -1;
  enum AVCodecID id = format & VIDEO_FORMAT_MASK_AV1 ? AV_CODEC_ID_AV1 :
                       format & VIDEO_FORMAT_MASK_H265 ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264;
  const AVCodec *codec = id == AV_CODEC_ID_AV1 ? avcodec_find_decoder_by_name("av1") : avcodec_find_decoder(id);
  if (!codec) return -1;
  /* Probe the codec's actual FFmpeg hardware configurations, then fall back to CPU.
   * Download is currently needed to hand planes to Serein's wgpu upload path.
   */
  for (int i = 0; ; i++) {
    const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
    if (!config) break;
    if (!(config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) continue;
    if (av_hwdevice_ctx_create(&hw_device, config->device_type, NULL, NULL, 0) < 0) continue;
    hw_format = config->pix_fmt;
    decoder = avcodec_alloc_context3(codec);
    if (!decoder) { cleanup_video(); return -1; }
    decoder->hw_device_ctx = av_buffer_ref(hw_device); decoder->get_format = select_format;
    decoder->flags |= AV_CODEC_FLAG_LOW_DELAY; decoder->thread_count = 1;
    if (avcodec_open2(decoder, codec, NULL) == 0) return 0;
    cleanup_video();
  }
  hw_format = AV_PIX_FMT_NONE;
  codec = avcodec_find_decoder(id);
  if (!codec) return -1;
  decoder = avcodec_alloc_context3(codec);
  if (!decoder) return -1;
  decoder->flags |= AV_CODEC_FLAG_LOW_DELAY;
  decoder->thread_count = 4; decoder->thread_type = FF_THREAD_SLICE;
  return avcodec_open2(decoder, codec, NULL);
}
static uint64_t micros(void) {
  struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t);
  return (uint64_t)t.tv_sec * 1000000 + t.tv_nsec / 1000;
}
static int emit_picture(AVFrame *decoded, uint64_t started) {
  AVFrame *software = NULL, *picture = decoded;
  bool hardware = decoded->format == hw_format && hw_format != AV_PIX_FMT_NONE;
  if (hardware) {
    software = av_frame_alloc();
    if (!software || av_hwframe_transfer_data(software, decoded, 0) < 0) { av_frame_free(&software); return -1; }
    av_frame_copy_props(software, decoded); picture = software;
  }
  int w = picture->width, h = picture->height;
  if (w <= 0 || h <= 0 || w > 3840 || h > 2160) { av_frame_free(&software); return -1; }
  bool nv12 = picture->format == AV_PIX_FMT_NV12;
  enum AVPixelFormat packed_format = nv12 ? AV_PIX_FMT_NV12 : AV_PIX_FMT_YUV420P;
  int size = av_image_get_buffer_size(packed_format, w, h, 1);
  if (size <= 0 || size > MAX_FRAME) { av_frame_free(&software); return -1; }
  unsigned char *data = malloc(16 + size);
  if (!data) { av_frame_free(&software); return -1; }
  be32(data, w); be32(data + 4, h); data[8] = nv12 ? 1 : 2;
  data[9] = picture->color_range == AVCOL_RANGE_JPEG ? 1 : 0;
  if (picture->colorspace == AVCOL_SPC_BT709 || (picture->colorspace == AVCOL_SPC_UNSPECIFIED && h >= 720)) data[9] |= 2;
  data[10] = hardware; data[11] = 0; be32(data + 12, (uint32_t)(micros() - started));
  if (picture->format == packed_format || picture->format == AV_PIX_FMT_YUVJ420P) {
    av_image_copy_to_buffer(data + 16, size, (const uint8_t *const *)picture->data, picture->linesize, packed_format, w, h, 1);
  } else {
    uint8_t *planes[4]; int strides[4];
    av_image_fill_arrays(planes, strides, data + 16, packed_format, w, h, 1);
    scaler = sws_getCachedContext(scaler, w, h, picture->format, w, h, packed_format, SWS_POINT, NULL, NULL, NULL);
    if (!scaler) { free(data); av_frame_free(&software); return -1; }
    sws_scale(scaler, (const uint8_t *const *)picture->data, picture->linesize, 0, h, planes, strides);
  }
  av_frame_free(&software); enqueue((Message){data, (size_t)size + 16, 'V'}); return 0;
}
static int submit(PDECODE_UNIT unit) {
  if (atomic_load(&ended)) return DR_OK;
  if (unit->fullLength <= 0 || unit->fullLength > MAX_ENCODED) return DR_NEED_IDR;
  AVPacket *packet = av_packet_alloc(); AVFrame *frame = av_frame_alloc();
  if (!packet || !frame || av_new_packet(packet, unit->fullLength) < 0) { av_packet_free(&packet); av_frame_free(&frame); return DR_NEED_IDR; }
  int at = 0;
  for (PLENTRY p = unit->bufferList; p; p = p->next) {
    if (p->length < 0 || p->length > unit->fullLength - at) { at = -1; break; }
    memcpy(packet->data + at, p->data, p->length); at += p->length;
  }
  uint64_t started = micros();
  if (at == unit->fullLength) atomic_fetch_add(&encoded_bytes, unit->fullLength);
  int result = at == unit->fullLength ? avcodec_send_packet(decoder, packet) : AVERROR_INVALIDDATA;
  av_packet_free(&packet);
  if (result >= 0) {
    while ((result = avcodec_receive_frame(decoder, frame)) >= 0) {
      if (emit_picture(frame, started) < 0) { result = AVERROR_INVALIDDATA; break; }
      av_frame_unref(frame);
    }
  }
  av_frame_free(&frame);
  if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return DR_OK;
  if (hw_device) {
    /* A device can open but not support the negotiated profile. Retry this codec
       in software on the next IDR instead of repeatedly failing a GPU surface. */
    const AVCodec *codec = avcodec_find_decoder(decoder->codec_id);
    cleanup_video(); hw_format = AV_PIX_FMT_NONE;
    decoder = avcodec_alloc_context3(codec);
    if (decoder) { decoder->flags |= AV_CODEC_FLAG_LOW_DELAY; decoder->thread_count = 4; decoder->thread_type = FF_THREAD_SLICE; avcodec_open2(decoder, codec, NULL); }
  } else if (decoder) avcodec_flush_buffers(decoder);
  return DR_NEED_IDR;
}
/* Advertise optional codecs only after decoding an actual sample on a hardware
 * surface, like Moonlight's decoder probing. Codec/context creation alone does
 * not establish that this GPU can decode HEVC or AV1. H.264 always has CPU fallback. */
static bool probe_hardware(const char *executable, const char *name, int format) {
  char path[4096];
  const char *slash = strrchr(executable, '/');
  if (!slash || slash - executable > 3000) return false;
  snprintf(path, sizeof(path), "%.*s/probes/%s", (int)(slash - executable), executable, name);
  FILE *sample = fopen(path, "rb"); if (!sample) return false;
  unsigned char bytes[65536]; size_t length = fread(bytes, 1, sizeof(bytes), sample);
  bool oversized = fgetc(sample) != EOF; fclose(sample);
  if (oversized || !length || setup_video(format, 1280, 720, 60, NULL, 0) != 0) { cleanup_video(); return false; }
  AVPacket *packet = av_packet_alloc(); AVFrame *frame = av_frame_alloc();
  bool supported = false;
  if (packet && frame && hw_device && av_new_packet(packet, length) == 0) {
    memcpy(packet->data, bytes, length);
    if (avcodec_send_packet(decoder, packet) == 0) {
      int result = avcodec_receive_frame(decoder, frame);
      if (result == AVERROR(EAGAIN)) { avcodec_send_packet(decoder, NULL); result = avcodec_receive_frame(decoder, frame); }
      supported = result == 0 && frame->format == hw_format;
    }
  }
  av_packet_free(&packet); av_frame_free(&frame); cleanup_video(); hw_format = AV_PIX_FMT_NONE;
  return supported;
}
static int audio_init(int config, const POPUS_MULTISTREAM_CONFIGURATION info, void *ctx, int flags) {
  (void)config; (void)ctx; (void)flags;
  if (info->sampleRate != 48000 || info->channelCount != 2 || info->samplesPerFrame > 5760) return -1;
  int e;
  opus = opus_multistream_decoder_create(info->sampleRate, 2, info->streams, info->coupledStreams, info->mapping, &e);
  return e;
}
static void audio_decode(char *data, int length) {
  if (!opus || length < 0 || length > 65536) return;
  float *pcm = malloc(MAX_AUDIO); if (!pcm) return;
  int frames = opus_multistream_decode_float(opus, (unsigned char *)data, length, pcm, 5760, 0);
  if (frames <= 0 || frames > 5760) { free(pcm); return; }
  enqueue((Message){(unsigned char *)pcm, frames * 2 * sizeof(float), 'A'});
}
static void audio_cleanup(void) { if (opus) opus_multistream_decoder_destroy(opus); opus = NULL; }
static void stop_writer(void) {
  pthread_mutex_lock(&lock);
  atomic_store(&ended, true);
  pthread_cond_broadcast(&available);
  pthread_mutex_unlock(&lock);
}
static void terminated(int code) { atomic_store(&failure, code); atomic_store(&terminated_called, true); stop_writer(); }
static void quiet(const char *format, ...) { (void)format; }
static void handle_signal(int sig) { (void)sig; interrupted = 1; }
int main(int argc, char **argv) {
  if (argc == 3 && strcmp(argv[1], "--make-certificate") == 0) {
    umask(0077);
    char cert[4096], key[4096], p12[4096];
    snprintf(cert, sizeof(cert), "%s/client.pem", argv[2]);
    snprintf(key, sizeof(key), "%s/key.pem", argv[2]);
    snprintf(p12, sizeof(p12), "%s/client.p12", argv[2]);
    CERT_KEY_PAIR pair = mkcert_generate(); mkcert_save(cert, p12, key, pair); mkcert_free(pair); return 0;
  }
  if (argc != 9) { fprintf(stderr, "usage: serein-moonlight HOST HTTP_PORT PRIVATE_DIR WIDTH HEIGHT FPS KBPS CERT_PEM\n"); return 2; }
  char pin[6];
  if (!fgets(pin, sizeof(pin), stdin) || strlen(pin) != 5 || pin[4] != '\n') return 2;
  pin[4] = 0;
  /* Only binary records go to the original stdout. Upstream chatter is discarded. */
  output = dup(STDOUT_FILENO); freopen("/dev/null", "w", stdout);
  signal(SIGPIPE, SIG_IGN); signal(SIGTERM, handle_signal); signal(SIGINT, handle_signal);
  umask(0077); av_log_set_level(AV_LOG_QUIET);
  setenv("SEREIN_MOONLIGHT_CERT", argv[8], 1);
  SERVER_DATA server = {0};
  if (gs_init(&server, argv[1], atoi(argv[2]), argv[3], 0, true) != GS_OK) return error("Moonlight could not reach Sunshine");
  if (!server.paired) {
    char identity_path[4096], identity[16];
    snprintf(identity_path, sizeof(identity_path), "%s/uniqueid.dat", argv[3]);
    FILE *identity_file = fopen(identity_path, "r");
    if (!identity_file || fread(identity, 1, sizeof(identity), identity_file) != sizeof(identity)) return error("Missing Moonlight pairing identity");
    fclose(identity_file);
    record('P', identity, sizeof(identity));
    if (gs_pair(&server, pin) != GS_OK) return error("Moonlight/Sunshine pairing failed");
  }
  record('R', NULL, 0); /* Cryptographic pairing, not merely PIN approval, completed. */
  PAPP_LIST apps = NULL;
  if (gs_applist(&server, &apps) != GS_OK || !apps) return error("Sunshine did not advertise a desktop");
  int app = apps->id;
  for (PAPP_LIST p = apps; p;) { PAPP_LIST next = p->next; if (p->name && strcmp(p->name, "Serein Desktop") == 0) app = p->id; free(p->name); free(p); p = next; }
  STREAM_CONFIGURATION config; LiInitializeStreamConfiguration(&config);
  config.width = atoi(argv[4]); config.height = atoi(argv[5]); config.fps = atoi(argv[6]); config.bitrate = atoi(argv[7]);
  if (config.width <= 0 || config.width > 3840 || config.height <= 0 || config.height > 2160 || config.fps < 15 || config.fps > 165 || config.bitrate < 250 || config.bitrate > 150000) return error("Invalid negotiated stream settings");
  config.supportedVideoFormats = VIDEO_FORMAT_H264;
  if (probe_hardware(argv[0], "hevc.bin", VIDEO_FORMAT_H265)) config.supportedVideoFormats |= VIDEO_FORMAT_H265;
  if (probe_hardware(argv[0], "av1.bin", VIDEO_FORMAT_AV1_MAIN8)) config.supportedVideoFormats |= VIDEO_FORMAT_AV1_MAIN8;
  config.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
  config.packetSize = 1024; config.streamingRemotely = STREAM_CFG_REMOTE;
  config.clientRefreshRateX100 = config.fps * 100; config.colorSpace = COLORSPACE_REC_709;
  config.colorRange = COLOR_RANGE_LIMITED; config.encryptionFlags = ENCFLG_ALL;
  int launch = gs_start_app(&server, &config, app, false, true, 0);
  /* Two paired viewers can both see an idle server before either launch completes.
   * Retry only a Sunshine protocol rejection. A transport failure has its own error. */
  if (launch == GS_ERROR) launch = gs_start_app(&server, &config, app, false, true, 0);
  if (launch != GS_OK)
    return error("Sunshine could not start desktop capture; check the selected monitor and host encoder");
  DECODER_RENDERER_CALLBACKS video; LiInitializeVideoCallbacks(&video);
  video.setup = setup_video; video.submitDecodeUnit = submit; video.cleanup = cleanup_video;
  video.capabilities = CAPABILITY_SLICES_PER_FRAME(4);
  AUDIO_RENDERER_CALLBACKS audio; LiInitializeAudioCallbacks(&audio);
  audio.init = audio_init; audio.decodeAndPlaySample = audio_decode; audio.cleanup = audio_cleanup;
  audio.capabilities = CAPABILITY_DIRECT_SUBMIT | CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION;
  CONNECTION_LISTENER_CALLBACKS listener; LiInitializeConnectionCallbacks(&listener);
  listener.connectionTerminated = terminated; listener.logMessage = quiet;
  pthread_t output_thread;
  if (pthread_create(&output_thread, NULL, writer, NULL)) return error("Could not start Moonlight output worker");
  int result = LiStartConnection(&server.serverInfo, &config, &listener, &video, &audio, NULL, 0, NULL, 0);
  if (result == 0) {
    while (!atomic_load(&ended) && !interrupted) {
      struct pollfd input = {STDIN_FILENO, POLLIN | POLLHUP, 0};
      if (poll(&input, 1, 100) > 0) { char command; if (read(STDIN_FILENO, &command, 1) <= 0 || command == 'Q') break; }
    }
  }
  stop_writer();
  /* Do not query native RTT while LiStopConnection tears down its control channel. */
  pthread_join(output_thread, NULL);
  LiStopConnection();
  free(latest_video.data);
  for (unsigned i = 0; i < audio_count; i++) free(audio_queue[(audio_head + i) % 8].data);
  if (result) {
    char message[160];
    snprintf(message, sizeof(message), "Moonlight could not establish the media connection (start code %d)", result);
    return error(message);
  }
  if (atomic_load(&terminated_called)) {
    char message[160];
    snprintf(message, sizeof(message), "Moonlight lost the Sunshine media connection (termination code %d)", atomic_load(&failure));
    return error(message);
  }
  return 0;
}
