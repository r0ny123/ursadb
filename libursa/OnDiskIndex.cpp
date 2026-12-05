#include "OnDiskIndex.h"

#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <fstream>

#include "Query.h"
#include "Utils.h"
#include "spdlog/spdlog.h"

#pragma pack(1)
struct OnDiskIndexHeader {
    uint32_t magic;
    uint32_t version;
    uint32_t raw_type;
    uint32_t reserved;
};
#pragma pack()

constexpr int DATA_OFFSET = 16;
constexpr uint64_t RUN_ARRAY_SIZE = (NUM_TRIGRAMS + 1) * sizeof(uint64_t);

OnDiskIndex::OnDiskIndex(const std::string &fname)
    : fname(fs::path(fname).filename()),
      fpath(fs::path(fname)),
      ndxfile(fname) {
    OnDiskIndexHeader header;

    index_size = ndxfile.size();

    if (index_size < DATA_OFFSET + RUN_ARRAY_SIZE) {
        throw std::runtime_error("corrupted index, file is too small");
    }

    ndxfile.pread(&header, sizeof(OnDiskIndexHeader), 0);

    if (header.magic != DB_MAGIC) {
        throw std::runtime_error("invalid magic, not a catdata");
    }

    if (header.version != OnDiskIndex::VERSION) {
        throw std::runtime_error("unsupported version");
    }

    if (!is_valid_index_type(header.raw_type)) {
        throw std::runtime_error("invalid index type");
    }

    if (header.reserved != 0) {
        throw std::runtime_error("reserved field != 0");
    }

    const uint64_t footer_start = index_size - RUN_ARRAY_SIZE;
    uint64_t first_offset;
    uint64_t last_offset;
    ndxfile.pread(&first_offset, sizeof(first_offset), footer_start);
    ndxfile.pread(&last_offset, sizeof(last_offset),
                  index_size - sizeof(last_offset));
    if (first_offset != DATA_OFFSET || last_offset != footer_start) {
        throw std::runtime_error("corrupted index footer: " + fname);
    }

    ntype = static_cast<IndexType>(header.raw_type);
    std::optional<FooterMap> mapped =
        FooterMap::try_map(ndxfile.get(), footer_start, RUN_ARRAY_SIZE);
    if (mapped) {
        footer.emplace(std::move(*mapped));
    }
}

namespace {

std::atomic<uint64_t> footer_bytes_mapped{0};
std::atomic<uint64_t> footers_mapped{0};

uint64_t footer_byte_budget() {
    struct rlimit limit;
    if (getrlimit(RLIMIT_AS, &limit) != 0 || limit.rlim_cur == RLIM_INFINITY) {
        return UINT64_MAX;
    }
    return limit.rlim_cur / 8;
}

uint64_t footer_count_budget() {
    static const uint64_t budget = [] {
        uint64_t max_maps = 65530;  // The kernel default.
        std::ifstream in("/proc/sys/vm/max_map_count");
        uint64_t value = 0;
        if (in >> value && value > 0) {
            max_maps = value;
        }
        return max_maps / 4;
    }();
    return budget;
}

bool reserve_footer(uint64_t length) {
    uint64_t byte_budget = footer_byte_budget();
    uint64_t bytes = footer_bytes_mapped.load();
    do {
        if (length > byte_budget || bytes > byte_budget - length) {
            return false;
        }
    } while (!footer_bytes_mapped.compare_exchange_weak(bytes, bytes + length));
    if (footers_mapped.fetch_add(1) >= footer_count_budget()) {
        footers_mapped.fetch_sub(1);
        footer_bytes_mapped.fetch_sub(length);
        return false;
    }
    return true;
}

void release_footer(uint64_t length) {
    footers_mapped.fetch_sub(1);
    footer_bytes_mapped.fetch_sub(length);
}

}  // namespace

std::optional<FooterMap> FooterMap::try_map(int fd, uint64_t offset,
                                            uint64_t length) {
    // mmap offsets must be page aligned, and the footer usually is not.
    auto page = static_cast<uint64_t>(sysconf(_SC_PAGESIZE));
    uint64_t aligned = offset - offset % page;
    uint64_t map_length = length + (offset - aligned);
    if (!reserve_footer(map_length)) {
        return std::nullopt;
    }
    void *base = mmap(nullptr, map_length, PROT_READ, MAP_SHARED, fd,
                      static_cast<off_t>(aligned));
    if (base == MAP_FAILED) {
        release_footer(map_length);
        spdlog::warn("Could not map an index footer, using pread");
        return std::nullopt;
    }
    // Lookups hit scattered ngrams, so readahead around a fault is wasted.
    madvise(base, map_length, MADV_RANDOM);
    return FooterMap(base, map_length,
                     static_cast<const uint8_t *>(base) + (offset - aligned));
}

FooterMap::FooterMap(FooterMap &&other) noexcept
    : base_(other.base_), length_(other.length_), offsets_(other.offsets_) {
    other.base_ = MAP_FAILED;
}

void FooterMap::read_pair(uint32_t first, uint64_t out[2]) const {
    std::memcpy(out, offsets_ + first * sizeof(uint64_t), 2 * sizeof(uint64_t));
}

FooterMap::~FooterMap() {
    if (base_ != MAP_FAILED) {
        munmap(base_, length_);
        release_footer(length_);
    }
}

// Returns all files with a given ngram
QueryResult OnDiskIndex::query(TriGram trigram, QueryCounters *counters) const {
    return QueryResult(std::move(query_primitive(trigram, &counters->reads())));
}

void OnDiskIndex::prefetch(TriGram trigram) const {
    std::pair<uint64_t, uint64_t> offsets = get_run_offsets(trigram);
    uint64_t length = offsets.second - offsets.first;
    ndxfile.prefetch(length, offsets.first);
}

std::pair<uint64_t, uint64_t> OnDiskIndex::get_run_offsets(
    TriGram trigram) const {
    if (trigram >= NUM_TRIGRAMS) {
        throw std::runtime_error("internal error: ngram out of range");
    }
    uint64_t ptrs[2];
    if (footer) {
        footer->read_pair(trigram, ptrs);
    } else {
        uint64_t offset =
            index_size - RUN_ARRAY_SIZE + trigram * sizeof(uint64_t);
        ndxfile.pread(ptrs, sizeof(ptrs), offset);
    }
    if (ptrs[0] < DATA_OFFSET || ptrs[0] > ptrs[1] ||
        ptrs[1] > index_size - RUN_ARRAY_SIZE) {
        throw std::runtime_error("corrupted index run offsets: " + fname);
    }
    return std::make_pair(ptrs[0], ptrs[1]);
}

SortedRun OnDiskIndex::get_run(uint64_t ptr, uint64_t next_ptr) const {
    uint64_t run_length = next_ptr - ptr;

    std::vector<uint8_t> run_bytes(run_length);
    ndxfile.pread(run_bytes.data(), run_length, ptr);
    return SortedRun(std::move(run_bytes));
}

SortedRun OnDiskIndex::query_primitive(TriGram trigram,
                                       QueryCounter *counter) const {
    auto op = QueryOperation(counter);
    std::pair<uint64_t, uint64_t> offsets = get_run_offsets(trigram);
    return get_run(offsets.first, offsets.second);
}

uint64_t OnDiskIndex::real_size() const { return fs::file_size(fpath); }

// Finds the biggest batch size starting from `trigram`, for which size of all
// runs is still not bigger than max_bytes. Every candidate batch is checked,
// including the one that ends at the last ngram. Returns 0 when even a single
// ngram does not fit; the caller must handle that case.
uint64_t find_max_batch(const std::vector<IndexMergeHelper> &indexes,
                        uint32_t trigram, uint64_t max_bytes) {
    const uint64_t max_size = NUM_TRIGRAMS - static_cast<uint64_t>(trigram);
    for (uint64_t i = 1; i <= max_size; i++) {
        uint64_t batch_bytes = 0;
        for (const auto &ndx : indexes) {
            batch_bytes += ndx.run(trigram, i).size();
        }
        if (batch_bytes > max_bytes) {
            return i - 1;
        }
    }
    return max_size;
}

// Merge the indexes, and stream the results to the `out` stream immediately.
// This function tries to batch reads, which makes it much more efficient on
// HDDs (on SSDs the difference is not noticeable).
// Instead of reading one ngram run at a time, read up to MAX_BATCH ngrams.
// In a special case of batch size=1, this is equivalent to the older method.
void OnDiskIndex::on_disk_merge_core(
    const std::vector<IndexMergeHelper> &indexes, RawFile *out, TaskSpec *task,
    uint64_t max_batch_bytes) {
    // Offsets to every run in the file (including the header).
    std::vector<uint64_t> offsets(NUM_TRIGRAMS + 1);

    // Current offset in the file (equal to size of the header intially).
    uint64_t out_offset = 16;

    // Vector used for all merge passes (to avoid unnecessary reallocations).
    std::vector<uint8_t> batch_vector(max_batch_bytes);
    uint8_t *batch_data = batch_vector.data();

    PosixRunWriter writer(out->get());

    // Main merge loop.
    TriGram trigram = 0;
    while (trigram < NUM_TRIGRAMS) {
        uint64_t batch_size = find_max_batch(indexes, trigram, max_batch_bytes);

        if (batch_size == 0) {
            // A single ngram is bigger than the batch buffer. Merge it one
            // source run at a time, with a buffer sized for that run.
            spdlog::warn("Ngram {} exceeds the merge batch, merging unbatched",
                         trigram);
            offsets[trigram] = out_offset;
            FileId base_files = 0;
            std::vector<uint8_t> run_data;
            for (const auto &ndx : indexes) {
                OnDiskRun run = ndx.run(trigram, 1);
                run_data.resize(run.size());
                ndx.index->ndxfile.pread(run_data.data(), run.size(),
                                         run.start());
                writer.write_raw(base_files, run_data.data(),
                                 run_data.data() + run.size());
                base_files += ndx.file_count;
            }
            out_offset += writer.bytes_written();
            writer.reset();
            if (task != nullptr) {
                task->add_progress(1);
            }
            trigram += 1;
            continue;
        }

        // Read batch_size runs at once. find_max_batch keeps them within
        // max_batch_bytes, so they fit in batch_vector.
        uint8_t *batch_ptr = batch_data;
        for (const auto &ndx : indexes) {
            OnDiskRun run = ndx.run(trigram, batch_size);
            ndx.index->ndxfile.pread(batch_ptr, run.size(), run.start());
            batch_ptr += run.size();
        }

        // Write the runs to the output file in a proper order.
        for (int i = 0; i < static_cast<int>(batch_size); i++) {
            offsets[trigram + i] = out_offset;
            uint64_t base_bytes = 0;
            FileId base_files = 0;
            for (const auto &ndx : indexes) {
                uint8_t *run_base = batch_data + base_bytes;
                uint8_t *run_start = run_base + ndx.run(trigram, i).size();
                uint8_t *run_end = run_base + ndx.run(trigram, i + 1).size();
                writer.write_raw(base_files, run_start, run_end);
                base_bytes += ndx.run(trigram, batch_size).size();
                base_files += ndx.file_count;
            }
            out_offset += writer.bytes_written();
            writer.reset();
        }

        // Bookkeeping - update progress and current trigram ndx.
        if (task != nullptr) {
            task->add_progress(batch_size);
        }
        trigram += batch_size;
    }
    writer.flush();

    // Write the footer - 128MB header with run offsets.
    offsets[NUM_TRIGRAMS] = out_offset;
    out->write<uint64_t>(offsets.data(), offsets.size());
}

// Creates necessary headers, and forwards the real work to merge_core
void OnDiskIndex::on_disk_merge(const fs::path &db_base,
                                const std::string &fname, IndexType merge_type,
                                const std::vector<IndexMergeHelper> &indexes,
                                TaskSpec *task, uint64_t max_batch_bytes) {
    RawFile out(db_base / fname, O_WRONLY | O_CREAT | O_EXCL, 0600);

    if (!std::all_of(indexes.begin(), indexes.end(),
                     [merge_type](const IndexMergeHelper &ndx) {
                         return ndx.index->ntype == merge_type;
                     })) {
        throw std::runtime_error("Unexpected index type during merge");
    }

    OnDiskIndexHeader header;
    header.magic = DB_MAGIC;
    header.version = OnDiskIndex::VERSION;
    header.raw_type = static_cast<uint32_t>(merge_type);
    header.reserved = 0;

    out.write(reinterpret_cast<uint8_t *>(&header), sizeof(header));

    on_disk_merge_core(indexes, &out, task, max_batch_bytes);
}

std::vector<uint64_t> OnDiskIndex::read_run_offsets() const {
    std::vector<uint64_t> run_offsets(NUM_TRIGRAMS + 1);
    ndxfile.pread(run_offsets.data(), RUN_ARRAY_SIZE,
                  index_size - RUN_ARRAY_SIZE);
    if (run_offsets.front() != DATA_OFFSET ||
        run_offsets.back() != index_size - RUN_ARRAY_SIZE ||
        !std::is_sorted(run_offsets.begin(), run_offsets.end())) {
        throw std::runtime_error("corrupted index footer: " + fname);
    }
    return run_offsets;
}
