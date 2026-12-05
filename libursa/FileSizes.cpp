#include "FileSizes.h"

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cerrno>
#include <cstring>
#include <stdexcept>
#include <system_error>

namespace {

void put_u32(std::vector<uint8_t> *out, uint32_t value) {
    const auto *raw = reinterpret_cast<const uint8_t *>(&value);
    out->insert(out->end(), raw, raw + sizeof(value));
}

void put_u64(std::vector<uint8_t> *out, uint64_t value) {
    const auto *raw = reinterpret_cast<const uint8_t *>(&value);
    out->insert(out->end(), raw, raw + sizeof(value));
}

template <typename T>
T get_at(const uint8_t *base, uint64_t offset) {
    T value;
    std::memcpy(&value, base + offset, sizeof(value));
    return value;
}

}  // namespace

FileSizes::FileSizes(const fs::path &path, uint64_t expected_count) {
    int fd;
    do {
        fd = ::open(path.c_str(), O_RDONLY | O_CLOEXEC);
    } while (fd < 0 && errno == EINTR);
    if (fd < 0) {
        throw std::system_error(errno, std::generic_category(),
                                "Failed to open " + path.string());
    }

    struct stat st {};
    if (::fstat(fd, &st) != 0) {
        const int error = errno;
        ::close(fd);
        throw std::system_error(error, std::generic_category(),
                                "Failed to stat " + path.string());
    }
    const auto bytes = static_cast<uint64_t>(st.st_size);
    if (!S_ISREG(st.st_mode) || bytes < HEADER_BYTES_V1) {
        ::close(fd);
        throw std::runtime_error("Size file has the wrong length: " +
                                 path.string());
    }

    void *map = ::mmap(nullptr, bytes, PROT_READ, MAP_SHARED, fd, 0);
    const int map_error = errno;
    // The mapping stays valid without the descriptor.
    ::close(fd);
    if (map == MAP_FAILED) {
        throw std::system_error(map_error, std::generic_category(),
                                "Failed to map " + path.string());
    }
    map_ = static_cast<const uint8_t *>(map);
    map_bytes_ = bytes;
    count_ = expected_count;

    auto fail = [&](const std::string &what) {
        ::munmap(map, bytes);
        map_ = nullptr;
        map_bytes_ = 0;
        count_ = 0;
        throw std::runtime_error(what + path.string());
    };

    const auto version = get_at<uint32_t>(map_, 4);
    if (get_at<uint32_t>(map_, 0) != MAGIC ||
        get_at<uint64_t>(map_, 8) != expected_count ||
        (version != 1 && version != VERSION)) {
        fail("Size file has a bad header: ");
    }
    header_bytes_ = version == 1 ? HEADER_BYTES_V1 : HEADER_BYTES;
    // Checked before any multiplication, so a huge count can't wrap.
    if (bytes < header_bytes_ || (bytes - header_bytes_) % sizeof(uint64_t) ||
        (bytes - header_bytes_) / sizeof(uint64_t) != expected_count) {
        fail("Size file has the wrong length: ");
    }
    if (version == VERSION &&
        get_at<uint64_t>(map_, 16) !=
            checksum(map_ + header_bytes_, expected_count)) {
        fail("Size file has a bad checksum: ");
    }
}

uint64_t FileSizes::checksum(const uint8_t *values, uint64_t count) {
    uint64_t h = 0x9E3779B97F4A7C15ULL ^ count;
    for (uint64_t i = 0; i < count; i++) {
        h = (h ^ get_at<uint64_t>(values, i * sizeof(uint64_t))) *
            0xFF51AFD7ED558CCDULL;
        h ^= h >> 32U;
    }
    return h;
}

FileSizes::FileSizes(FileSizes &&other) noexcept
    : map_(other.map_),
      map_bytes_(other.map_bytes_),
      count_(other.count_),
      header_bytes_(other.header_bytes_) {
    other.map_ = nullptr;
    other.map_bytes_ = 0;
    other.count_ = 0;
}

FileSizes::~FileSizes() {
    if (map_ != nullptr) {
        ::munmap(const_cast<uint8_t *>(map_), map_bytes_);
    }
}

uint64_t FileSizes::get(FileId fid) const {
    if (fid >= count_) {
        return UNKNOWN;
    }
    return get_at<uint64_t>(map_, header_bytes_ + fid * sizeof(uint64_t));
}

FileSizes::Writer::Writer(const fs::path &path, uint64_t count)
    : path_(path), expected_(count), sum_(0x9E3779B97F4A7C15ULL ^ count) {
    do {
        fd_ =
            ::open(path.c_str(), O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
    } while (fd_ < 0 && errno == EINTR);
    if (fd_ < 0) {
        throw std::system_error(errno, std::generic_category(),
                                "Failed to create " + path.string());
    }
    put_u32(&buffer_, MAGIC);
    put_u32(&buffer_, VERSION);
    put_u64(&buffer_, count);
    put_u64(&buffer_, 0);  // checksum, filled in by finish()
}

FileSizes::Writer::~Writer() {
    if (fd_ >= 0) {
        ::close(fd_);
    }
}

void FileSizes::Writer::flush() {
    size_t done = 0;
    while (done < buffer_.size()) {
        const ssize_t result =
            ::write(fd_, buffer_.data() + done, buffer_.size() - done);
        if (result < 0 && errno == EINTR) {
            continue;
        }
        if (result <= 0) {
            throw std::system_error(result == 0 ? EIO : errno,
                                    std::generic_category(),
                                    "Failed to write " + path_.string());
        }
        done += result;
    }
    buffer_.clear();
}

void FileSizes::Writer::append(uint64_t size) {
    constexpr size_t FLUSH_BYTES = 1U << 16U;
    put_u64(&buffer_, size);
    sum_ = (sum_ ^ size) * 0xFF51AFD7ED558CCDULL;
    sum_ ^= sum_ >> 32U;
    written_ += 1;
    if (buffer_.size() >= FLUSH_BYTES) {
        flush();
    }
}

void FileSizes::Writer::finish() {
    if (written_ != expected_) {
        throw std::runtime_error("Size file is incomplete: " + path_.string());
    }
    flush();
    const ssize_t put = ::pwrite(fd_, &sum_, sizeof(sum_), 16);
    if (put != static_cast<ssize_t>(sizeof(sum_))) {
        throw std::system_error(put < 0 ? errno : EIO, std::generic_category(),
                                "Failed to write " + path_.string());
    }
    const int result = ::close(fd_);
    fd_ = -1;
    if (result != 0) {
        throw std::system_error(errno, std::generic_category(),
                                "Failed to close " + path_.string());
    }
}

void FileSizes::write(const fs::path &path,
                      const std::vector<uint64_t> &sizes) {
    Writer writer(path, sizes.size());
    for (uint64_t size : sizes) {
        writer.append(size);
    }
    writer.finish();
}
