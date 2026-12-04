// Native CDM host. Licenses and keys stay inside the installed DRM module.
#define NOMINMAX
#include "include/content_decryption_module.h"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <fcntl.h>
#include <functional>
#include <io.h>
#include <stdexcept>
#include <string>
#include <vector>
#include <windows.h>

constexpr uint32_t kBound = 65536;
using Clock = std::chrono::steady_clock;

std::vector<uint8_t> ReadFrame() {
  uint32_t length = 0;
  if (fread(&length, 4, 1, stdin) != 1 || !length || length > kBound)
    throw std::runtime_error("invalid input frame");
  std::vector<uint8_t> data(length);
  if (fread(data.data(), 1, length, stdin) != length)
    throw std::runtime_error("truncated input frame");
  return data;
}

void WriteFrame(const std::vector<uint8_t> &data) {
  auto length = static_cast<uint32_t>(data.size());
  if (!length || length > kBound || fwrite(&length, 4, 1, stdout) != 1 ||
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

int wmain(int argc, wchar_t **argv) {
  if (argc != 2) {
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
      host.v12 = static_cast<cdm::ContentDecryptionModule_12 *>(
          create(12, key_system, sizeof(key_system) - 1, GetHost, &host));
      if (!host.v12)
        host.v11 = static_cast<cdm::ContentDecryptionModule_11 *>(
            create(11, key_system, sizeof(key_system) - 1, GetHost, &host));
      if (!host.v12 && !host.v11)
        throw std::runtime_error("CDM interface 11/12 unavailable");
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
