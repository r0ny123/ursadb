#pragma once

#include <string>

#include "DatabaseSnapshot.h"
#include "DatasetBuilder.h"
#include "OnDiskDataset.h"

class Indexer {
    const DatabaseSnapshot *snap;
    std::vector<IndexType> types;
    DatasetBuilder flat_builder;
    DatasetBuilder bitmap_builder;
    std::vector<std::unique_ptr<OnDiskDataset>> created_datasets;
    // Set when finalize() succeeds. Until then the created datasets belong to
    // nobody, so the destructor removes them.
    bool finalized = false;

    std::vector<const OnDiskDataset *> created_dataset_ptrs();
    void make_spill(DatasetBuilder &builder);
    void register_dataset(const std::string &dataset_name);
    void remove_dataset(const OnDiskDataset *dataset_ptr);

   public:
    Indexer(const DatabaseSnapshot *snap, const std::vector<IndexType> &types);
    Indexer(const Indexer &) = delete;
    Indexer &operator=(const Indexer &) = delete;
    // If indexing failed (finalize() never returned), removes the files of
    // every dataset created so far, so a failed index or reindex leaves
    // nothing behind.
    ~Indexer();
    void index(const std::string &target);
    std::vector<const OnDiskDataset *> finalize();
};
