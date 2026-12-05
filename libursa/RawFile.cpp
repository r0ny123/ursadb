#include <sys/stat.h>
#include <unistd.h>

#include <cerrno>
#include <system_error>

#include "OnDiskIndex.h"

RawFile::RawFile(const std::string &fname, int flags, int mode) {
    fd = ::open(fname.c_str(), flags, mode);
    if (fd < 0) {
        throw std::system_error(errno, std::generic_category(),
                                "RawFile::RawFile: open for " + fname);
    }
}

RawFile::RawFile(RawFile &&other) {
    fd = other.fd;
    other.fd = -1;
}

RawFile::~RawFile() {
    if (fd != -1) {
        close(fd);
    }
}

uint64_t RawFile::size() const {
    struct stat st;
    if (::fstat(fd, &st) != 0) {
        throw std::system_error(errno, std::generic_category(),
                                "RawFile::size: fstat failed");
    }
    return st.st_size;
}

void RawFile::pread(void *buf, size_t to_read, off_t offset) const {
    auto *buf_raw = static_cast<char *>(buf);
    while (to_read > 0) {
        ssize_t result = ::pread(fd, buf_raw, to_read, offset);
        if (result < 0) {
            if (errno == EINTR) {
                continue;
            }
            throw std::system_error(errno, std::generic_category(),
                                    "RawFile::pread: pread failed");
        }
        if (result == 0) {
            throw std::runtime_error("RawFile::pread: unexpected end of file");
        }
        buf_raw += result;
        offset += result;
        to_read -= result;
    }
}

void RawFile::prefetch(size_t size, off_t offset) const {
    // Nothing to read. Worse, a zero length tells posix_fadvise to cover
    // everything up to the end of the file, so the kernel would walk the
    // page cache over the rest of it for nothing.
    if (size == 0) {
        return;
    }
    ::posix_fadvise(fd, offset, size, POSIX_FADV_WILLNEED);
}

template <typename T>
void RawFile::write(const T *buf, size_t count) {
    const auto *buf_raw = reinterpret_cast<const char *>(buf);
    uint64_t to_write = count * sizeof(T);
    while (to_write > 0) {
        ssize_t result = ::write(fd, buf_raw, to_write);
        if (result < 0 && errno == EINTR) {
            continue;
        }
        if (result <= 0) {
            throw std::system_error(result == 0 ? EIO : errno,
                                    std::generic_category(),
                                    "RawFile::write: write failed");
        }
        buf_raw += result;
        to_write -= result;
    }
}

template void RawFile::write(const uint8_t *, size_t);
template void RawFile::write(const uint32_t *, size_t);
template void RawFile::write(const uint64_t *, size_t);
