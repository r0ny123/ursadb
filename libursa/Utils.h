#pragma once

#include <experimental/filesystem>
#include <functional>
#include <limits>
#include <optional>
#include <set>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

#include "Core.h"
#include "QString.h"

using TrigramCallback = std::function<void(TriGram)>;

// Trigram generator - will call callback for every availbale trigram.
using TrigramGenerator = void (*)(const uint8_t *mem, uint64_t size,
                                  const TrigramCallback &callback);

// Validator for the token value. First parameter is offset, second token char.
using TokenValidator = std::function<bool(uint32_t, uint8_t)>;

// TODO get rid of this define
namespace fs = std::experimental::filesystem;

std::string_view get_version_string();
std::string random_hex_string(uint64_t length);

// Returns a function that can be used to generate ngrams of the specified type.
TrigramGenerator get_generator_for(IndexType type);

// Returns a number of bytes needed for ngram of the specified type.
size_t get_ngram_size_for(IndexType type);

void gen_trigrams(const uint8_t *mem, uint64_t size, const TrigramCallback &cb);
void gen_b64grams(const uint8_t *mem, uint64_t size, const TrigramCallback &cb);
void gen_wide_b64grams(const uint8_t *mem, uint64_t size,
                       const TrigramCallback &cb);
void gen_h4grams(const uint8_t *mem, uint64_t size, const TrigramCallback &cb);

void combinations(const QString &qstr, size_t len, const TrigramGenerator &gen,
                  const TrigramCallback &cb);

// Converts ngram from raw representation to compressed 3byte id.
std::optional<TriGram> convert_gram(IndexType type, uint64_t source);
std::optional<TriGram> convert_gram(IndexType type, int index,
                                    const QString &string);

template <TrigramGenerator gen>
std::vector<TriGram> get_trigrams_eager(const uint8_t *mem, size_t size) {
    std::vector<TriGram> out;

    gen(mem, size, [&](auto val) { out.push_back(val); });

    return out;
}

uint64_t get_milli_timestamp();

using TrigramGetter = std::vector<TriGram> (*)(const uint8_t *, size_t);
constexpr TrigramGetter get_trigrams = get_trigrams_eager<gen_trigrams>;
constexpr TrigramGetter get_b64grams = get_trigrams_eager<gen_b64grams>;
constexpr TrigramGetter get_wide_b64grams =
    get_trigrams_eager<gen_wide_b64grams>;
constexpr TrigramGetter get_h4grams = get_trigrams_eager<gen_h4grams>;

// Represents an object that can be used to write runs (increasing sequences
// of integers - in our case, FileIds. Runs are written in a compressed way -
// only differences between consecutive values are saved, and variable length
// encoding is used.
class RunWriter {
    std::ostream *out;
    uint64_t out_bytes;
    int64_t prev;

   public:
    // Create a new clean instance of RunWriter.
    RunWriter(std::ostream *out) : out(out), out_bytes(0), prev(-1) {}

    // Write next FileId to the output stream
    void write(FileId next);

    // How many bytes was written by this RunWriter object so far.
    uint64_t written_bytes() { return out_bytes; }
};

// Equivalent to RunWriter, but uses file descriptors instead of ostream.
// Also buffers intermediate results explicitly.
// Eventually we'll migrate everything to this class.
class PosixRunWriter {
    int fd_;
    uint64_t out_bytes_;
    int64_t prev_;
    std::vector<uint8_t> buffer_;

   public:
    // Creates a new clean instance of RunWriter.
    PosixRunWriter(int fd) : fd_(fd), out_bytes_(0), prev_(-1), buffer_() {}

    PosixRunWriter(const PosixRunWriter &other) = delete;
    PosixRunWriter(PosixRunWriter &&other) = default;
    // Never throws. Unflushed data is discarded and logged: callers must
    // call flush() on the normal path to learn about write errors.
    ~PosixRunWriter();

    // Writes next FileId to the output stream.
    void write(FileId next);

    // Writes run of FileIds without decompressing them.
    void write_raw(FileId base, uint8_t *start, const uint8_t *end);

    // Flush buffered changes to the backing fd. Retries short writes and
    // throws std::system_error when the data can't be written.
    void flush();

    // How many bytes were written by this RunWriter object so far
    uint64_t bytes_written() const { return out_bytes_; }

    void reset() {
        out_bytes_ = 0;
        prev_ = -1;
    }
};

// "Run" here means a sorted list of FileIDs.
// A "compressed" run format is described in the documentation
// "ondiskformat.md", in the "Index" section. It's a variable length
// encoding that stores date more efficiently. Uncompressed format is a vector.
// Functions here convert from one representation to another.
uint64_t compress_run(const std::vector<FileId> &run, std::ostream &out);
// Throws std::runtime_error when the bytes are not a valid run.
std::vector<FileId> read_compressed_run(const uint8_t *start,
                                        const uint8_t *end);

// Throws std::runtime_error("corrupted run: <what>"). Kept out of line, so
// the hot decoding paths below stay small.
[[noreturn]] void throw_corrupted_run(const char *what);

// Reads one variable length integer from [*ptr, end) and moves *ptr past it.
// Every byte holds 7 bits, lowest first, and the high bit says that more
// bytes follow. A run ending in the middle of a number, or a number that
// doesn't fit in 64 bits, is corrupted data: throw instead of reading past
// the end or shifting by 64 or more.
inline uint64_t read_vle(const uint8_t **ptr, const uint8_t *end) {
    constexpr uint32_t LAST_SHIFT = 63;
    const uint8_t *pos = *ptr;
    // Most numbers in a run are one byte long.
    if (pos < end && *pos < 0x80U) {
        *ptr = pos + 1;
        return *pos;
    }
    uint64_t acc = 0;
    if (end - pos >= 10) {
        // Far enough from the end that no number can run past it.
        for (uint32_t shift = 0; shift < LAST_SHIFT; shift += 7) {
            const uint64_t byte = *pos++;
            acc |= (byte & 0x7FU) << shift;
            if ((byte & 0x80U) == 0) {
                *ptr = pos;
                return acc;
            }
        }
        if (*pos > 1) {
            throw_corrupted_run("number exceeds 64 bits");
        }
        acc |= uint64_t{*pos} << LAST_SHIFT;
        *ptr = pos + 1;
        return acc;
    }
    for (uint32_t shift = 0; pos < end; shift += 7) {
        const uint64_t byte = *pos++;
        const uint64_t bits = byte & 0x7FU;
        if (shift == LAST_SHIFT && (bits > 1 || (byte & 0x80U) != 0)) {
            throw_corrupted_run("number exceeds 64 bits");
        }
        acc |= bits << shift;
        if ((byte & 0x80U) == 0) {
            *ptr = pos;
            return acc;
        }
    }
    throw_corrupted_run("truncated number");
}

// Returns the FileId that is `delta` above `next_min`, the smallest id the
// next element of a run may have. Throws if it doesn't fit in a FileId.
inline FileId next_run_id(uint64_t next_min, uint64_t delta) {
    constexpr uint64_t MAX_ID = std::numeric_limits<FileId>::max();
    // One check on the sum. next_min is at most 2^32, so if the 64-bit
    // addition wraps the result is smaller than next_min.
    const uint64_t next = next_min + delta;
    if (next > MAX_ID || next < next_min) {
        throw_corrupted_run("file id out of range");
    }
    return static_cast<FileId>(next);
}

std::string get_index_type_name(IndexType type);
std::optional<IndexType> index_type_from_string(const std::string &type);

constexpr int get_b64_value(uint8_t character) {
    constexpr int ALPHABET_SIZE = 'Z' - 'A' + 1;
    if (character >= 'A' && character <= 'Z') {
        return character - 'A';
    } else if (character >= 'a' && character <= 'z') {
        return character - 'a' + ALPHABET_SIZE;
    } else if (character >= '0' && character <= '9') {
        return character - '0' + (2 * ALPHABET_SIZE);
    } else if (character == ' ') {
        return 2 * ALPHABET_SIZE + 10;
    } else if (character == '\n') {
        return 2 * ALPHABET_SIZE + 10 + 1;
    } else {
        return -1;
    }
}

// Flushes a file (or a directory entry list) to stable storage.
// Throws std::system_error on failure.
void fsync_path(const fs::path &path);

// Replaces `target` with `contents` so that after a crash the file holds
// either the old or the new contents: the data is written to a temporary
// file in the same directory, fsynced, renamed over the target, and then
// the directory itself is fsynced.
// Failures before the rename throw std::system_error and leave the target
// untouched, so callers can roll back. A failure after the rename aborts the
// process: the new contents are already visible but may not be durable.
void write_file_atomically(const fs::path &target, std::string_view contents);

void store_dataset(const fs::path &db_base, const std::string &fname,
                   const std::set<std::string> &index_names,
                   const std::string &fname_list,
                   std::optional<std::string_view> fname_cache,
                   const std::set<std::string> &taints,
                   std::optional<std::string_view> fname_sizes = std::nullopt);

std::string bin_str_to_hex(const std::string &str);
