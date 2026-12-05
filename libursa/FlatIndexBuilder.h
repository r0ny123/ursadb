#pragma once

#include <array>
#include <string>
#include <vector>

#include "Core.h"
#include "IndexBuilder.h"

class FlatIndexBuilder : public IndexBuilder {
    // Contains uint64_t values in the following format:
    // [trigram: 24 bits] [file_id: 40 bits]
    std::vector<uint64_t> raw_data;
    FileId max_fileid_;

    void add_trigram(FileId fid, TriGram val);

   public:
    FlatIndexBuilder(IndexType ntype);
    virtual ~FlatIndexBuilder() = default;

    void add_file(FileId fid, const uint8_t *data, size_t size);
    void save(const std::string &fname);
    bool can_still_add(uint64_t bytes, int file_count) const;
};

// Writes `records` ([trigram: 24 bits] [file_id: 40 bits], sorted and
// deduplicated) to `fd` as one run per trigram, and fills `offsets`
// (NUM_TRIGRAMS + 1 entries) with the file offset of every run, the first one
// starting at `offset`. Returns the offset just past the last run.
uint64_t write_flat_runs(const std::vector<uint64_t> &records, int fd,
                         uint64_t offset, std::vector<uint64_t> *offsets);
