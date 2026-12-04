// Native CDM host. Licenses and keys stay inside the installed DRM module.
#define NOMINMAX
#include "include/content_decryption_module.h"
#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fcntl.h>
#include <filesystem>
#include <fstream>
#include <functional>
#include <io.h>
#include <memory>
#include <stdexcept>
#include <string>
#include <vector>
#include <windows.h>
extern "C" {
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/encryption_info.h>
#include <libavutil/log.h>
}

constexpr uint32_t kBound = 65536;
using Clock = std::chrono::steady_clock;

std::vector<uint8_t> ReadFrame(uint32_t bound = kBound) {
  uint32_t length = 0;
  if (fread(&length, 4, 1, stdin) != 1 || !length || length > bound)
    throw std::runtime_error("invalid input frame");
  std::vector<uint8_t> data(length);
  if (fread(data.data(), 1, length, stdin) != length)
    throw std::runtime_error("truncated input frame");
  return data;
}

void WriteFrame(const std::vector<uint8_t> &data, uint32_t bound = kBound) {
  auto length = static_cast<uint32_t>(data.size());
  if (!length || length > bound || fwrite(&length, 4, 1, stdout) != 1 ||
      fwrite(data.data(), 1, length, stdout) != length || fflush(stdout))
    throw std::runtime_error("output frame failed");
}

class Buffer final : public cdm::Buffer {
public:
  explicit Buffer(uint32_t size) : bytes_(size) {}
  void Destroy() override { delete this; }
  uint32_t Capacity() const override {
    return static_cast<uint32_t>(bytes_.size());
  }
  uint8_t *Data() override { return bytes_.data(); }
  void SetSize(uint32_t size) override {
    if (size > bytes_.size())
      throw std::runtime_error("CDM buffer overflow");
    size_ = size;
  }
  uint32_t Size() const override { return size_; }

private:
  std::vector<uint8_t> bytes_;
  uint32_t size_ = 0;
};

class Host final : public cdm::Host_11, public cdm::Host_12 {
public:
  cdm::ContentDecryptionModule_11 *v11 = nullptr;
  cdm::ContentDecryptionModule_12 *v12 = nullptr;
  bool initialized = false, rejected = false;
  uint32_t resolved = 0, usable_keys = 0;
  std::string session;
  std::vector<uint8_t> message;

  template <class F> void Call(F f) {
    if (v12)
      f(v12);
    else
      f(v11);
  }
  cdm::Buffer *Allocate(uint32_t capacity) override {
    if (capacity > 16 * 1024 * 1024)
      return nullptr;
    try {
      return new Buffer(capacity);
    } catch (...) {
      return nullptr;
    }
  }
  void SetTimer(int64_t delay, void *context) override {
    if (timers_.size() >= 128) {
      rejected = true;
      return;
    }
    timers_.push_back(
        {Clock::now() + std::chrono::milliseconds(std::max<int64_t>(0, delay)),
         context});
  }
  cdm::Time GetCurrentWallTime() override {
    return std::chrono::duration<double>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
  }
  void OnInitialized(bool success) override {
    initialized = success;
    rejected = !success;
  }
  void OnResolveKeyStatusPromise(uint32_t, cdm::KeyStatus) override {}
  void OnResolveKeyStatusPromise(uint32_t, cdm::KeyStatus_2) override {}
  void OnResolveNewSessionPromise(uint32_t id, const char *value,
                                  uint32_t size) override {
    if (!value || !size || size > 1024) {
      rejected = true;
      return;
    }
    session.assign(value, size);
    resolved = id;
  }
  void OnResolvePromise(uint32_t id) override { resolved = id; }
  void OnRejectPromise(uint32_t id, cdm::Exception exception, uint32_t code,
                       const char *, uint32_t) override {
    fprintf(stderr, "native CDM: promise=%u exception=%u system_code=%u\n", id,
            static_cast<unsigned>(exception), code);
    rejected = true;
  }
  void OnSessionMessage(const char *, uint32_t, cdm::MessageType type,
                        const char *data, uint32_t size) override {
    if (type != cdm::kLicenseRequest || !data || !size || size > kBound) {
      rejected = true;
      return;
    }
    message.assign(data, data + size);
  }
  template <class T> void Keys(const T *keys, uint32_t count) {
    usable_keys = 0;
    if (count > 128) {
      rejected = true;
      return;
    }
    for (uint32_t i = 0; i < count; ++i)
      if (static_cast<unsigned>(keys[i].status) == 0)
        ++usable_keys;
  }
  void OnSessionKeysChange(const char *, uint32_t, bool,
                           const cdm::KeyInformation *keys,
                           uint32_t count) override {
    Keys(keys, count);
  }
  void OnSessionKeysChange(const char *, uint32_t, bool,
                           const cdm::KeyInformation_2 *keys,
                           uint32_t count) override {
    Keys(keys, count);
  }
  void OnExpirationChange(const char *, uint32_t, cdm::Time) override {}
  void OnSessionClosed(const char *, uint32_t) override {}
  void SendPlatformChallenge(const char *, uint32_t, const char *,
                             uint32_t) override {
    cdm::PlatformChallengeResponse response{};
    Call([&](auto *module) { module->OnPlatformChallengeResponse(response); });
  }
  void EnableOutputProtection(uint32_t) override {}
  void QueryOutputProtectionStatus() override {
    Call([](auto *module) {
      module->OnQueryOutputProtectionStatus(cdm::kQueryFailed, 0, 0);
    });
  }
  void OnDeferredInitializationDone(cdm::StreamType, cdm::Status) override {}
  cdm::FileIO *CreateFileIO(cdm::FileIOClient *) override { return nullptr; }
  void RequestStorageId(uint32_t version) override {
    Call([&](auto *module) { module->OnStorageId(version, nullptr, 0); });
  }
  void ReportMetrics(cdm::MetricName, uint64_t) override {}

  void Wait(const std::function<bool()> &ready) {
    auto deadline = Clock::now() + std::chrono::seconds(10);
    while (!ready()) {
      if (rejected)
        throw std::runtime_error("CDM rejected operation");
      if (Clock::now() >= deadline)
        throw std::runtime_error("CDM operation timed out");
      for (size_t i = 0; i < timers_.size();) {
        if (timers_[i].first > Clock::now()) {
          ++i;
          continue;
        }
        void *context = timers_[i].second;
        timers_.erase(timers_.begin() + i);
        Call([&](auto *module) { module->TimerExpired(context); });
      }
      Sleep(5);
    }
    if (rejected)
      throw std::runtime_error("CDM rejected operation");
  }
  ~Host() {
    if (v12 || v11)
      Call([](auto *module) { module->Destroy(); });
  }

private:
  std::vector<std::pair<Clock::time_point, void *>> timers_;
};

void *GetHost(int version, void *data) {
  auto *host = static_cast<Host *>(data);
  if (version == 12)
    return static_cast<cdm::Host_12 *>(host);
  if (version == 11)
    return static_cast<cdm::Host_11 *>(host);
  return nullptr;
}

namespace ff {
#define FF_API_LIST(F)                                                         \
  F(avformat_alloc_context)                                                    \
  F(avio_alloc_context)                                                        \
  F(av_malloc)                                                                 \
  F(av_freep)                                                                  \
  F(avio_context_free)                                                         \
  F(avformat_open_input)                                                       \
  F(avformat_close_input)                                                      \
  F(av_read_frame)                                                             \
  F(av_packet_alloc)                                                           \
  F(av_packet_unref)                                                           \
  F(av_packet_free) F(av_packet_get_side_data) F(av_packet_make_writable)      \
      F(avcodec_find_decoder) F(avcodec_alloc_context3)                        \
          F(avcodec_parameters_to_context) F(avcodec_open2)                    \
              F(avcodec_send_packet) F(avcodec_receive_frame)                  \
                  F(av_frame_alloc) F(av_frame_unref) F(av_frame_free)         \
                      F(avcodec_free_context)                                  \
                          F(av_encryption_info_get_side_data)                  \
                              F(av_encryption_info_free) F(av_log_set_level)
#define FF_DECLARE(name) decltype(&::name) name = nullptr;
FF_API_LIST(FF_DECLARE)
#undef FF_DECLARE
#define FF_STRING_INNER(value) #value
#define FF_STRING(value) FF_STRING_INNER(value)
void Load() {
  wchar_t executable[32768];
  DWORD length = GetModuleFileNameW(nullptr, executable, 32768);
  if (!length || length == 32768)
    throw std::runtime_error("helper path unavailable");
  auto root = std::filesystem::path(executable).parent_path();
  HMODULE libraries[3] = {};
  const char *names[] = {
      "avutil-" FF_STRING(LIBAVUTIL_VERSION_MAJOR) ".dll",
      "avcodec-" FF_STRING(LIBAVCODEC_VERSION_MAJOR) ".dll",
      "avformat-" FF_STRING(LIBAVFORMAT_VERSION_MAJOR) ".dll"};
  for (size_t i = 0; i < 3; ++i) {
    libraries[i] = LoadLibraryExW((root / names[i]).c_str(), nullptr,
                                  LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
                                      LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
    if (!libraries[i])
      throw std::runtime_error("native FFmpeg DLL load failed");
  }
#define FF_LOAD(name)                                                          \
  for (HMODULE library : libraries) {                                          \
    if (!name)                                                                 \
      name = reinterpret_cast<decltype(name)>(GetProcAddress(library, #name)); \
  }                                                                            \
  if (!name)                                                                   \
    throw std::runtime_error("native FFmpeg export missing: " #name);
  FF_API_LIST(FF_LOAD)
#undef FF_LOAD
  av_log_set_level(AV_LOG_QUIET);
}
} // namespace ff

class Block final : public cdm::DecryptedBlock {
public:
  cdm::Buffer *buffer = nullptr;
  int64_t timestamp = 0;
  ~Block() {
    if (buffer)
      buffer->Destroy();
  }
  void SetDecryptedBuffer(cdm::Buffer *value) override { buffer = value; }
  cdm::Buffer *DecryptedBuffer() override { return buffer; }
  void SetTimestamp(int64_t value) override { timestamp = value; }
  int64_t Timestamp() const override { return timestamp; }
};

struct MediaInput {
  const std::vector<uint8_t> &bytes;
  int64_t position = 0;
  AVFormatContext *format = nullptr;
  AVIOContext *io = nullptr;
  AVCodecContext *decoder = nullptr;
  AVPacket *packet = nullptr;
  AVFrame *frame = nullptr;
  explicit MediaInput(const std::vector<uint8_t> &data) : bytes(data) {}
  ~MediaInput() {
    if (frame)
      ff::av_frame_free(&frame);
    if (packet)
      ff::av_packet_free(&packet);
    if (decoder)
      ff::avcodec_free_context(&decoder);
    if (format)
      ff::avformat_close_input(&format);
    if (io) {
      ff::av_freep(&io->buffer);
      ff::avio_context_free(&io);
    }
  }
  static int Read(void *context, uint8_t *buffer, int size) {
    auto &input = *static_cast<MediaInput *>(context);
    if (input.position >= static_cast<int64_t>(input.bytes.size()))
      return AVERROR_EOF;
    int count = static_cast<int>(
        std::min<int64_t>(size, input.bytes.size() - input.position));
    memcpy(buffer, input.bytes.data() + input.position, count);
    input.position += count;
    return count;
  }
  static int64_t Seek(void *context, int64_t offset, int whence) {
    auto &input = *static_cast<MediaInput *>(context);
    if (whence == AVSEEK_SIZE)
      return input.bytes.size();
    whence &= ~AVSEEK_FORCE;
    int64_t base = whence == SEEK_SET   ? 0
                   : whence == SEEK_CUR ? input.position
                   : whence == SEEK_END
                       ? static_cast<int64_t>(input.bytes.size())
                       : -1;
    if (base < 0 || offset < -base ||
        offset > static_cast<int64_t>(input.bytes.size()) - base)
      return AVERROR(EINVAL);
    input.position = base + offset;
    return input.position;
  }
};

void OpenMedia(MediaInput &input) {
  auto *buffer = static_cast<uint8_t *>(ff::av_malloc(32768));
  if (!buffer)
    throw std::runtime_error("media buffer allocation failed");
  input.io = ff::avio_alloc_context(buffer, 32768, 0, &input, MediaInput::Read,
                                    nullptr, MediaInput::Seek);
  if (!input.io) {
    ff::av_freep(&buffer);
    throw std::runtime_error("media IO allocation failed");
  }
  input.format = ff::avformat_alloc_context();
  if (!input.format)
    throw std::runtime_error("demux allocation failed");
  input.format->pb = input.io;
  input.format->flags |= AVFMT_FLAG_CUSTOM_IO;
  if (ff::avformat_open_input(&input.format, nullptr, nullptr, nullptr) < 0)
    throw std::runtime_error("encrypted MP4 demux failed");
}

std::vector<cdm::SubsampleEntry> CencSubsamples(const AVEncryptionInfo &info,
                                                uint32_t packet_size) {
  if (info.subsample_count > 1024)
    throw std::runtime_error("CENC subsample count exceeds bound");
  std::vector<cdm::SubsampleEntry> entries;
  if (info.subsample_count == 0) {
    // FFmpeg uses an empty list for whole-sample encryption; the CDM needs its
    // range.
    entries.push_back({0, packet_size});
  } else {
    for (uint32_t i = 0; i < info.subsample_count; ++i)
      entries.push_back({info.subsamples[i].bytes_of_clear_data,
                         info.subsamples[i].bytes_of_protected_data});
  }
  uint64_t bytes = 0;
  for (const auto &entry : entries)
    bytes += uint64_t(entry.clear_bytes) + entry.cipher_bytes;
  if (bytes != packet_size)
    throw std::runtime_error("CENC subsample ranges do not cover packet");
  return entries;
}

int InspectSample(const wchar_t *path) {
  try {
    auto size = std::filesystem::file_size(path);
    if (!size || size > 1024 * 1024)
      throw std::runtime_error("fixture exceeds bound");
    std::ifstream file(std::filesystem::path(path), std::ios::binary);
    std::vector<uint8_t> bytes(static_cast<size_t>(size));
    if (!file.read(reinterpret_cast<char *>(bytes.data()), bytes.size()))
      throw std::runtime_error("fixture read failed");
    ff::Load();
    MediaInput input(bytes);
    OpenMedia(input);
    input.packet = ff::av_packet_alloc();
    if (!input.packet)
      throw std::runtime_error("fixture packet allocation failed");
    unsigned packets = 0, encrypted = 0;
    while (packets < 512 &&
           ff::av_read_frame(input.format, input.packet) >= 0) {
      ++packets;
      size_t side_size = 0;
      if (const auto *side = ff::av_packet_get_side_data(
              input.packet, AV_PKT_DATA_ENCRYPTION_INFO, &side_size)) {
        std::unique_ptr<AVEncryptionInfo, decltype(ff::av_encryption_info_free)>
            info(ff::av_encryption_info_get_side_data(side, side_size),
                 ff::av_encryption_info_free);
        if (!info || input.packet->size <= 0)
          throw std::runtime_error("invalid fixture encryption metadata");
        auto entries = CencSubsamples(*info, input.packet->size);
        if (info->subsample_count == 0 &&
            (entries.size() != 1 || entries[0].clear_bytes != 0 ||
             entries[0].cipher_bytes !=
                 static_cast<uint32_t>(input.packet->size)))
          throw std::runtime_error(
              "whole-sample fixture was not mapped for CDM");
        ++encrypted;
      }
      ff::av_packet_unref(input.packet);
    }
    fprintf(stderr, "synthetic CENC fixture: packets=%u encrypted=%u\n",
            packets, encrypted);
    if (!packets || !encrypted)
      throw std::runtime_error("fixture produced no encrypted packets");
    return 0;
  } catch (const std::exception &error) {
    fprintf(stderr, "synthetic CENC fixture failed: %s\n", error.what());
    return 1;
  }
}

void DecodeSample(Host &host, const std::vector<uint8_t> &bytes,
                  bool emit_pcm) {
  wchar_t capture_path[32768];
  DWORD capture_length = GetEnvironmentVariableW(L"PSST_ENCRYPTED_SAMPLE_PATH",
                                                 capture_path, 32768);
  if (capture_length) {
    if (capture_length >= 32768 ||
        !std::filesystem::path(capture_path).is_absolute())
      throw std::runtime_error("invalid encrypted diagnostic sample path");
    std::ofstream capture(std::filesystem::path(capture_path),
                          std::ios::binary);
    if (!capture.write(reinterpret_cast<const char *>(bytes.data()),
                       bytes.size()))
      throw std::runtime_error("encrypted diagnostic sample capture failed");
    fprintf(stderr, "native MP4: saved bounded encrypted diagnostic input\n");
  }
  ff::Load();
  MediaInput input(bytes);
  OpenMedia(input);
  int stream = -1;
  for (unsigned i = 0; i < input.format->nb_streams; ++i)
    if (input.format->streams[i]->codecpar->codec_id == AV_CODEC_ID_AAC) {
      stream = i;
      break;
    }
  if (stream < 0)
    throw std::runtime_error("MP4 has no AAC stream");
  const AVCodec *codec = ff::avcodec_find_decoder(AV_CODEC_ID_AAC);
  input.decoder = ff::avcodec_alloc_context3(codec);
  if (!codec || !input.decoder ||
      ff::avcodec_parameters_to_context(
          input.decoder, input.format->streams[stream]->codecpar) < 0 ||
      ff::avcodec_open2(input.decoder, codec, nullptr) < 0)
    throw std::runtime_error("native AAC decoder initialization failed");
  input.packet = ff::av_packet_alloc();
  input.frame = ff::av_frame_alloc();
  if (!input.packet || !input.frame)
    throw std::runtime_error("audio packet allocation failed");
  uint32_t decrypted = 0, samples = 0, rate = 0, channels = 0;
  uint32_t verified_samples = 0;
  unsigned packets = 0, audio_packets = 0;
  int read_result = 0;
  std::vector<float> pcm;
  // A CENC stream may begin with clear samples before protected fragments.
  for (unsigned count = 0; count < 32768 && verified_samples < 96000; ++count) {
    read_result = ff::av_read_frame(input.format, input.packet);
    if (read_result < 0)
      break;
    ++packets;
    if (input.packet->stream_index != stream) {
      ff::av_packet_unref(input.packet);
      continue;
    }
    ++audio_packets;
    size_t size = 0;
    const uint8_t *side = ff::av_packet_get_side_data(
        input.packet, AV_PKT_DATA_ENCRYPTION_INFO, &size);
    if (side) {
      std::unique_ptr<AVEncryptionInfo, decltype(ff::av_encryption_info_free)>
          info(ff::av_encryption_info_get_side_data(side, size),
               ff::av_encryption_info_free);
      if (!info || info->scheme != 0x63656e63u || info->key_id_size != 16 ||
          (info->iv_size != 8 && info->iv_size != 16) ||
          info->subsample_count > 1024 || input.packet->size <= 0 ||
          input.packet->size > static_cast<int>(kBound))
        throw std::runtime_error("unsupported CENC sample metadata");
      auto subsamples = CencSubsamples(*info, input.packet->size);
      uint64_t protected_bytes = 0;
      for (const auto &entry : subsamples)
        protected_bytes += entry.cipher_bytes;
      if (!decrypted)
        fprintf(stderr,
                "native CDM: whole-sample mapping source_subsamples=%u "
                "cdm_subsamples=%zu\n",
                info->subsample_count, subsamples.size());
      cdm::InputBuffer_2 encrypted{};
      encrypted.data = input.packet->data;
      encrypted.data_size = input.packet->size;
      encrypted.encryption_scheme = cdm::EncryptionScheme::kCenc;
      encrypted.key_id = info->key_id;
      encrypted.key_id_size = info->key_id_size;
      encrypted.iv = info->iv;
      encrypted.iv_size = info->iv_size;
      encrypted.subsamples = subsamples.data();
      encrypted.num_subsamples = static_cast<uint32_t>(subsamples.size());
      Block block;
      cdm::Status status = cdm::kDecryptError;
      host.Call(
          [&](auto *module) { status = module->Decrypt(encrypted, &block); });
      if (status != cdm::kSuccess || !block.buffer ||
          block.buffer->Size() != static_cast<uint32_t>(input.packet->size)) {
        fprintf(stderr, "native CDM: decrypt status=%u\n",
                static_cast<unsigned>(status));
        throw std::runtime_error("native CDM sample decryption failed");
      }
      if (ff::av_packet_make_writable(input.packet) < 0)
        throw std::runtime_error("packet allocation failed");
      if (!decrypted && protected_bytes) {
        size_t changed = 0, nonzero = 0;
        for (uint32_t i = 0; i < block.buffer->Size(); ++i) {
          changed += input.packet->data[i] != block.buffer->Data()[i];
          nonzero += block.buffer->Data()[i] != 0;
        }
        fprintf(
            stderr,
            "native CDM: protected sample bytes=%u changed=%zu nonzero=%zu\n",
            block.buffer->Size(), changed, nonzero);
        if (!changed)
          throw std::runtime_error("CDM returned encrypted sample unchanged");
      }
      memcpy(input.packet->data, block.buffer->Data(), block.buffer->Size());
      if (protected_bytes)
        ++decrypted;
    }
    if (ff::avcodec_send_packet(input.decoder, input.packet) < 0) {
      fprintf(stderr,
              "native MP4: AAC rejection at packet=%u encrypted_packets=%u "
              "decoded_samples=%u encryption_side_data=%zu\n",
              packets, decrypted, samples, size);
      throw std::runtime_error("decrypted AAC packet rejected by decoder");
    }
    ff::av_packet_unref(input.packet);
    while (ff::avcodec_receive_frame(input.decoder, input.frame) == 0) {
      samples += input.frame->nb_samples;
      rate = input.frame->sample_rate;
      channels = input.frame->ch_layout.nb_channels;
      if (decrypted)
        verified_samples += input.frame->nb_samples;
      if (emit_pcm && decrypted) {
        if (channels < 1 || channels > 8 || input.frame->nb_samples < 0 ||
            pcm.size() +
                    static_cast<size_t>(input.frame->nb_samples) * channels >
                1024 * 1024)
          throw std::runtime_error("decoded PCM exceeds sample bound");
        if (input.frame->format != AV_SAMPLE_FMT_FLTP &&
            input.frame->format != AV_SAMPLE_FMT_FLT)
          throw std::runtime_error("unsupported decoded PCM format");
        for (int sample = 0; sample < input.frame->nb_samples; ++sample)
          for (unsigned channel = 0; channel < channels; ++channel) {
            const auto *data = reinterpret_cast<const float *>(
                input.frame->extended_data
                    [input.frame->format == AV_SAMPLE_FMT_FLTP ? channel : 0]);
            float value = data[input.frame->format == AV_SAMPLE_FMT_FLTP
                                   ? sample
                                   : sample * channels + channel];
            if (!std::isfinite(value))
              throw std::runtime_error("decoded PCM is not finite");
            pcm.push_back(value);
          }
      }
      ff::av_frame_unref(input.frame);
    }
  }
  fprintf(stderr,
          "native MP4: streams=%u packets=%u audio_packets=%u "
          "encrypted_packets=%u decoded_samples=%u read_result=%d\n",
          input.format->nb_streams, packets, audio_packets, decrypted, samples,
          read_result);
  if (!decrypted || !verified_samples || !rate || !channels)
    throw std::runtime_error("no decrypted audio samples decoded");
  fprintf(stderr,
          "native CDM: decrypted_packets=%u decoded_samples=%u sample_rate=%u "
          "channels=%u; no audio device opened\n",
          decrypted, verified_samples, rate, channels);
  std::vector<uint8_t> stats(16);
  uint32_t values[] = {decrypted, verified_samples, rate, channels};
  memcpy(stats.data(), values, sizeof(values));
  WriteFrame(stats);
  if (emit_pcm) {
    std::vector<uint8_t> bytes(pcm.size() * sizeof(float));
    memcpy(bytes.data(), pcm.data(), bytes.size());
    WriteFrame(bytes, 4 * 1024 * 1024);
  }
}

int wmain(int argc, wchar_t **argv) {
  if (argc == 3 && wcscmp(argv[1], L"--inspect-fixture") == 0)
    return InspectSample(argv[2]);
  if (argc != 2 && (argc != 3 || (wcscmp(argv[2], L"--decode-sample") != 0 &&
                                  wcscmp(argv[2], L"--decode-pcm") != 0))) {
    fprintf(stderr, "expected absolute CDM DLL path\n");
    return 2;
  }
  _setmode(_fileno(stdin), _O_BINARY);
  _setmode(_fileno(stdout), _O_BINARY);
  HMODULE library = LoadLibraryExW(argv[1], nullptr,
                                   LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
                                       LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
  if (!library) {
    fprintf(stderr, "native CDM: DLL load failed, code=%lu\n", GetLastError());
    return 1;
  }
  auto initialize = reinterpret_cast<decltype(&InitializeCdmModule_4)>(
      GetProcAddress(library, "InitializeCdmModule_4"));
  auto create = reinterpret_cast<decltype(&CreateCdmInstance)>(
      GetProcAddress(library, "CreateCdmInstance"));
  auto deinitialize = reinterpret_cast<decltype(&DeinitializeCdmModule)>(
      GetProcAddress(library, "DeinitializeCdmModule"));
  int result = 1;
  if (initialize && create && deinitialize) {
    initialize();
    try {
      Host host;
      constexpr char key_system[] = "com.widevine.alpha";
      wchar_t requested[8] = {};
      DWORD requested_length =
          GetEnvironmentVariableW(L"PSST_CDM_INTERFACE", requested, 8);
      if (requested_length >= 8)
        throw std::runtime_error("requested CDM interface exceeds bound");
      if (requested_length && wcscmp(requested, L"11") != 0 &&
          wcscmp(requested, L"12") != 0)
        throw std::runtime_error("unsupported requested CDM interface");
      if (!requested_length || wcscmp(requested, L"11") == 0)
        host.v11 = static_cast<cdm::ContentDecryptionModule_11 *>(
            create(11, key_system, sizeof(key_system) - 1, GetHost, &host));
      if ((!requested_length && !host.v11) || wcscmp(requested, L"12") == 0)
        host.v12 = static_cast<cdm::ContentDecryptionModule_12 *>(
            create(12, key_system, sizeof(key_system) - 1, GetHost, &host));
      if (!host.v12 && !host.v11)
        throw std::runtime_error("CDM interface 11/12 unavailable");
      fprintf(stderr, "native CDM: interface=%d\n", host.v11 ? 11 : 12);
      host.Call([](auto *module) { module->Initialize(false, false, false); });
      host.Wait([&] { return host.initialized; });
      fprintf(stderr, "native CDM: initialized temporary session host\n");
      auto certificate = ReadFrame();
      host.Call([&](auto *module) {
        module->SetServerCertificate(1, certificate.data(),
                                     static_cast<uint32_t>(certificate.size()));
      });
      host.Wait([&] { return host.resolved == 1; });
      auto pssh = ReadFrame();
      host.Call([&](auto *module) {
        module->CreateSessionAndGenerateRequest(
            2, cdm::kTemporary, cdm::kCenc, pssh.data(),
            static_cast<uint32_t>(pssh.size()));
      });
      host.Wait([&] { return !host.message.empty() && !host.session.empty(); });
      fprintf(stderr, "native CDM: generated challenge, bytes=%zu\n",
              host.message.size());
      WriteFrame(host.message);
      auto license = ReadFrame();
      host.Call([&](auto *module) {
        module->UpdateSession(
            3, host.session.data(), static_cast<uint32_t>(host.session.size()),
            license.data(), static_cast<uint32_t>(license.size()));
      });
      host.Wait([&] { return host.resolved == 3 && host.usable_keys > 0; });
      fprintf(stderr,
              "native CDM: license installed, usable_keys=%u; audio decryption "
              "untested\n",
              host.usable_keys);
      WriteFrame(std::vector<uint8_t>{1});
      if (argc == 3)
        DecodeSample(host, ReadFrame(16 * 1024 * 1024),
                     wcscmp(argv[2], L"--decode-pcm") == 0);
      result = 0;
    } catch (const std::exception &e) {
      fprintf(stderr, "native CDM failed: %s\n", e.what());
    }
    deinitialize();
  } else {
    fprintf(stderr, "native CDM: required exports missing\n");
  }
  FreeLibrary(library);
  return result;
}
