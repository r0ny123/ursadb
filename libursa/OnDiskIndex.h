#pragma once

#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "Core.h"
#include "QString.h"
#include "QueryCounters.h"
#include "QueryResult.h"
#include "RawFile.h"
#include "Task.h"
#include "Utils.h"

struct IndexMergeHelper;

// Read-only mapping of an index footer (the run offset array). Every ngram
// lookup used to pread 16 bytes from it; with the mapping a lookup is two
// loads.
//
// A footer is 128 MiB of address space whatever the index size, so mappings
// share one process-wide budget: at most 1/8 of RLIMIT_AS when that is set
// (the rest is left for merges and queries), and at most a quarter of
// vm.max_map_count mappings. Indexes past the budget use pread as before.
//
// The file must not shrink while mapped: a read past the new end raises
// SIGBUS instead of an error. ursadb never truncates or rewrites index files
// in place (merges write new files, drops unlink), so only something outside
// ursadb, or a media error, can trigger that.
class FooterMap {
    void *base_;
    size_t length_;
    // Start of the offset array. Not necessarily aligned for uint64_t.
    const uint8_t *offsets_;

    FooterMap(void *base, size_t length, const uint8_t *offsets)
        : base_(base), length_(length), offsets_(offsets) {}

   public:
    // Maps `length` bytes at `offset`, or returns nothing when the budget is
    // used up or the mapping fails.
    static std::optional<FooterMap> try_map(int fd, uint64_t offset,
                                            uint64_t length);
    FooterMap(FooterMap &&other) noexcept;
    FooterMap(const FooterMap &) = delete;
    FooterMap &operator=(const FooterMap &) = delete;
    FooterMap &operator=(FooterMap &&) = delete;
    ~FooterMap();

    // Copies the offsets of runs `first` and `first + 1`.
    void read_pair(uint32_t first, uint64_t out[2]) const;
};

class OnDiskIndex {
    uint64_t index_size;
    std::string fname;
    fs::path fpath;
    RawFile ndxfile;
    IndexType ntype;
    std::optional<FooterMap> footer;

    static constexpr uint32_t VERSION = 6;
    SortedRun get_run(uint64_t ptr, uint64_t next_ptr) const;
    SortedRun query_primitive(TriGram trigram, QueryCounter *counter) const;
    std::pair<uint64_t, uint64_t> get_run_offsets(TriGram trigram) const;

    static void on_disk_merge_core(const std::vector<IndexMergeHelper> &indexes,
                                   RawFile *out, TaskSpec *task,
                                   uint64_t max_batch_bytes);

   public:
    // How much RAM the merge spends on the run cache during the batched
    // stream pass. Ngrams bigger than this are merged one run at a time.
    static constexpr uint64_t MAX_BATCH_BYTES = 1024ULL * 1024ULL * 1024ULL;

    explicit OnDiskIndex(const std::string &fname);
    OnDiskIndex(const OnDiskIndex &) = delete;
    OnDiskIndex(OnDiskIndex &&) = default;

    const std::string &get_fname() const { return fname; }
    const fs::path &get_fpath() const { return fpath; }
    IndexType index_type() const { return ntype; }
    QueryResult query(TriGram trigram, QueryCounters *counters) const;
    void prefetch(TriGram trigram) const;

    uint64_t real_size() const;
    // True if lookups go through a mapped footer, false if they use pread.
    bool footer_mapped() const { return footer.has_value(); }
    static void on_disk_merge(const fs::path &db_base, const std::string &fname,
                              IndexType merge_type,
                              const std::vector<IndexMergeHelper> &indexes,
                              TaskSpec *task,
                              uint64_t max_batch_bytes = MAX_BATCH_BYTES);
    std::vector<uint64_t> read_run_offsets() const;
};

class OnDiskRun {
    uint64_t start_;
    uint64_t end_;

   public:
    OnDiskRun(uint64_t start, uint64_t end) : start_(start), end_(end) {}
    uint64_t end() const { return end_; }
    uint64_t start() const { return start_; }
    uint64_t size() const { return end_ - start_; }
};

struct IndexMergeHelper {
    const OnDiskIndex *index;
    uint32_t file_count;
    std::vector<uint64_t> run_offset_cache;

    IndexMergeHelper(const OnDiskIndex *index, uint32_t file_count,
                     std::vector<uint64_t> &&run_offset_cache)
        : index(index),
          file_count(file_count),
          run_offset_cache(std::move(run_offset_cache)) {}
    IndexMergeHelper(const IndexMergeHelper &) = delete;
    IndexMergeHelper(IndexMergeHelper &&) = default;

    OnDiskRun run(uint32_t gram, size_t count = 1) const {
        return OnDiskRun(run_offset_cache[gram],
                         run_offset_cache[gram + count]);
    }
};
