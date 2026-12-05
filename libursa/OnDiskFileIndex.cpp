#include "OnDiskFileIndex.h"

#include <fcntl.h>
#include <unistd.h>

#include <algorithm>
#include <fstream>
#include <vector>

#include "Utils.h"
#include "spdlog/spdlog.h"

namespace {

// Flush a file (or directory) to stable storage. Throws on failure.
void fsync_path(const fs::path &path) {
    int fd = ::open(path.c_str(), O_RDONLY);
    if (fd < 0) {
        throw std::runtime_error("failed to open for fsync: " + path.string());
    }
    int rc = ::fsync(fd);
    ::close(fd);
    if (rc != 0) {
        throw std::runtime_error("fsync failed: " + path.string());
    }
}

}  // namespace

// A namecache is derived data: it holds one uint64 offset per file name in
// the files list, plus a final offset equal to the size of the files list.
// A cache torn by a crash (or written by an older version without an atomic
// rename) must never be trusted, because a short cache shifts file ids and
// returns wrong file names. A legacy cache can also have the right length
// but a zeroed hole in the middle, so every offset is checked: they must
// start at 0, strictly increase, and end exactly at the files list size.
// Returns true when the cache is consistent.
bool OnDiskFileIndex::namecache_is_valid() const {
    const fs::path cache_path = db_base / cache_fname;
    uint64_t cache_size = fs::file_size(cache_path);
    if (cache_size < sizeof(uint64_t) || cache_size % sizeof(uint64_t) != 0) {
        return false;
    }
    uint64_t files_size = fs::file_size(db_base / files_fname);
    RawFile cache(cache_path.string());

    // Read in chunks to bound memory use on very large datasets.
    constexpr uint64_t kChunkEntries = 64 * 1024;
    std::vector<uint64_t> chunk(kChunkEntries);
    uint64_t total_entries = cache_size / sizeof(uint64_t);
    uint64_t prev = 0;
    for (uint64_t pos = 0; pos < total_entries; pos += kChunkEntries) {
        uint64_t n = std::min(kChunkEntries, total_entries - pos);
        cache.pread(chunk.data(), n * sizeof(uint64_t), pos * sizeof(uint64_t));
        for (uint64_t i = 0; i < n; i++) {
            uint64_t offset = chunk[i];
            if (pos + i == 0) {
                if (offset != 0) {
                    return false;
                }
            } else if (offset <= prev) {
                return false;
            }
            prev = offset;
        }
    }
    return prev == files_size;
}

void OnDiskFileIndex::generate_namecache_file() {
    spdlog::debug("Namecache {} not found or invalid, generating", cache_fname);

    // Write to a temporary file, fsync, then atomically rename, so a crash
    // never leaves a torn namecache under the final name.
    const fs::path final_path = db_base / cache_fname;
    // The temporary name is unique, so two regenerators never collide, and
    // ends in the database name, so Trim treats a leftover as an orphan.
    const fs::path tmp_path =
        db_base / ("tmp." + random_hex_string(8) + "." + cache_fname);

    std::ofstream of;
    of.exceptions(std::ofstream::badbit | std::ofstream::failbit);
    of.open(tmp_path, std::ofstream::binary | std::ofstream::trunc);

    uint64_t offset = 0;
    uint64_t count = 0;
    for_each_filename([&of, &offset, &count](const std::string &fname) {
        of.write(reinterpret_cast<char *>(&offset), sizeof(offset));
        offset += fname.size() + 1;
        count += 1;
    });
    file_count = count;
    of.write(reinterpret_cast<char *>(&offset), sizeof(offset));
    of.flush();
    of.close();
    fsync_path(tmp_path);
    fs::rename(tmp_path, final_path);
    fsync_path(db_base);
    spdlog::info("SAVE: {}", cache_fname);
}

OnDiskFileIndex::OnDiskFileIndex(const fs::path &db_base,
                                 const std::string &files_fname,
                                 const std::string &cache_fname)
    : db_base(db_base),
      files_fname(files_fname),
      cache_fname(cache_fname),
      files_file(db_base / files_fname) {  // <- cool race condition here
    if (fs::exists(db_base / cache_fname) && namecache_is_valid()) {
        file_count = fs::file_size(db_base / cache_fname) / 8 - 1;
    } else {
        if (fs::exists(db_base / cache_fname)) {
            spdlog::warn("Namecache {} is inconsistent, regenerating",
                         cache_fname);
        }
        generate_namecache_file();
    }
    cache_file.emplace(db_base / cache_fname);
}

std::string OnDiskFileIndex::get_file_name(FileId fid) const {
    if (fid >= file_count) {
        throw std::runtime_error("file id out of range of the namecache");
    }
    uint64_t ptrs[2];
    cache_file->pread(&ptrs, sizeof(ptrs), fid * sizeof(uint64_t));

    if (ptrs[1] <= ptrs[0]) {
        throw std::runtime_error("corrupted namecache: non-increasing offsets");
    }
    uint64_t filename_start = ptrs[0];
    uint64_t filename_end = ptrs[1] - 1;
    uint64_t filename_length = filename_end - filename_start;

    std::string filename(filename_length, '\x00');
    files_file.pread(filename.data(), filename_length, filename_start);
    return filename;
}

void OnDiskFileIndex::for_each_filename(
    const std::function<void(const std::string &)> &cb) const {
    std::string filename;
    std::ifstream inf(db_base / files_fname, std::ifstream::binary);
    if (!inf) {
        throw std::runtime_error("failed to open files list: " + files_fname);
    }

    while (std::getline(inf, filename)) {
        if (!filename.empty()) {
            cb(filename);
        }
    }
    if (inf.bad()) {
        throw std::runtime_error("failed to read files list: " + files_fname);
    }
}
