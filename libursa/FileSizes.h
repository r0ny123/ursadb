#pragma once

#include <cstdint>
#include <experimental/filesystem>
#include <vector>

#include "Core.h"

// TODO get rid of this define
namespace fs = std::experimental::filesystem;

// The byte length of every file in a dataset, as it was when the file was
// indexed. Lives in a side file next to the dataset ("sizes.<dataset>"):
//
//   uint32  magic     "SIZE"
//   uint32  version   2
//   uint64  count     number of files in the dataset
//   uint64  checksum  of the size[] values
//   uint64  size[count]  one per FileId, UNKNOWN when the size isn't known
//
// Version 1 files have no checksum field (the values start right after
// count) and are still read, with only the header and length checked.
// A checksum mismatch makes the whole file unusable, so every size of the
// dataset is treated as unknown rather than trusting rotten values.
//
// Sizes are only ever used to drop files from a result, so everything here
// errs on the side of "unknown": a file with an unknown size passes every
// size filter. Datasets written before this file existed don't have one, and
// all of their sizes are unknown.
//
// The size is the length of the bytes the ngrams were generated from. Like
// the ngrams themselves it describes the file as it was at index time: if a
// file is replaced or truncated on disk afterwards, both go stale together,
// and a size bound can then drop a file whose current contents would match.
// Indexed files are expected not to change; reindex the dataset if they do.
class FileSizes {
    const uint8_t *map_ = nullptr;
    uint64_t map_bytes_ = 0;
    uint64_t count_ = 0;
    uint64_t header_bytes_ = HEADER_BYTES;

   public:
    static constexpr uint64_t UNKNOWN = UINT64_MAX;
    static constexpr uint32_t MAGIC = 0x455A4953;
    static constexpr uint32_t VERSION = 2;
    static constexpr uint64_t HEADER_BYTES_V1 = 16;
    static constexpr uint64_t HEADER_BYTES = 24;

    // Cheap order-sensitive hash of a run of size values.
    static uint64_t checksum(const uint8_t *values, uint64_t count);

    // Maps a size file. Throws std::runtime_error when the file is malformed
    // or isn't for exactly `expected_count` files, and std::system_error
    // when it can't be read.
    FileSizes(const fs::path &path, uint64_t expected_count);
    ~FileSizes();
    FileSizes(const FileSizes &) = delete;
    FileSizes &operator=(const FileSizes &) = delete;
    FileSizes(FileSizes &&other) noexcept;
    FileSizes &operator=(FileSizes &&) = delete;

    uint64_t count() const { return count_; }

    // Size of the given file, or UNKNOWN (also for ids out of range).
    uint64_t get(FileId fid) const;

    // Streams a size file to disk. The file isn't durable until the caller
    // fsyncs it, which store_dataset() does before the dataset refers to it.
    class Writer {
        int fd_;
        fs::path path_;
        uint64_t written_ = 0;
        uint64_t expected_;
        uint64_t sum_;
        std::vector<uint8_t> buffer_;

        void flush();

       public:
        Writer(const fs::path &path, uint64_t count);
        ~Writer();
        Writer(const Writer &) = delete;
        Writer &operator=(const Writer &) = delete;

        void append(uint64_t size);
        // Flushes and closes. Throws if fewer or more than `count` sizes
        // were appended, or when the data can't be written.
        void finish();
    };

    static void write(const fs::path &path, const std::vector<uint64_t> &sizes);
};
