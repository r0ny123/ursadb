#pragma once

#include <optional>
#include <set>
#include <string>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include "Core.h"
#include "OnDiskFileIndex.h"
#include "OnDiskIndex.h"
#include "Query.h"
#include "QueryResult.h"
#include "ResultWriter.h"
#include "Task.h"

class OnDiskDataset {
    std::string name;
    fs::path db_base;
    std::optional<OnDiskFileIndex> files_index;
    std::vector<OnDiskIndex> indices;
    std::set<std::string> taints;

    bool is_taint_compatible(const OnDiskDataset &other) const {
        return taints == other.taints;
    }
    std::string get_file_name(FileId fid) const;
    QueryResult query(const Query &query, QueryCounters *counters) const;
    const OnDiskIndex &get_index_with_type(IndexType index_type) const;
    void drop_file(const std::string &fname) const;
    static void merge_files(const fs::path &db_base, const std::string &outname,
                            const std::vector<const OnDiskDataset *> &datasets,
                            TaskSpec *task);

   public:
    explicit OnDiskDataset(const fs::path &db_base, std::string fname);
    const std::string &get_name() const;
    fs::path get_base() const;
    const std::string &get_files_fname() const {
        return files_index->get_files_fname();
    }
    const std::string &get_fname_cache_fname() const {
        return files_index->get_cache_fname();
    }
    void toggle_taint(const std::string &taint);
    bool has_all_taints(const std::set<std::string> &taints) const;
    // Runs a query that was already planned and optimised for this
    // dataset's index types (see index_types()).
    void execute_plan(const Query &plan, ResultWriter *out,
                      QueryCounters *counters) const;
    // The index types of this dataset. A query plan depends only on these.
    std::set<IndexType> index_types() const;
    uint64_t get_file_count() const { return files_index->get_file_count(); }
    void for_each_filename(std::function<void(const std::string &)> cb) const {
        files_index->for_each_filename(cb);
    }
    // Merges `datasets` into a new dataset called `outname`. On failure every
    // file of the new dataset is removed before the exception is rethrown.
    static void merge(const fs::path &db_base, const std::string &outname,
                      const std::vector<const OnDiskDataset *> &datasets,
                      TaskSpec *task);
    // Removes every file a dataset called `name` can have, complete or not:
    // its metadata, the index of each type, the file list and the namecache.
    // Used to clean up after a failed save or merge, so missing files are
    // fine. Never throws.
    static void remove_files(const fs::path &db_base, const std::string &name);
    void save();
    void drop();
    std::string get_id() const;
    const std::vector<OnDiskIndex> &get_indexes() const { return indices; }
    const std::set<std::string> &get_taints() const { return taints; }
    static std::vector<const OnDiskDataset *> get_compact_candidates(
        const std::vector<const OnDiskDataset *> &datasets);

    // Returns vectors of compatible datasets. Datasets are called compatible
    // when they can be merged with each other - they have the same types and
    // the same taints.
    static std::vector<std::vector<const OnDiskDataset *>>
    get_compatible_datasets(const std::vector<const OnDiskDataset *> &datasets);
};
