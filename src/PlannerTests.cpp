// Tests for the query planner and the query execution path.

#include <utility>
#include <vector>

#include "catch/Catch.h"
#include "libursa/OnDiskIndex.h"
#include "libursa/SortedRun.h"

TEST_CASE("moving a run keeps its buffer", "[move]") {
    std::vector<uint32_t> ids{1, 5, 9, 1000};
    SortedRun run(std::move(ids));
    const uint32_t *data = run.decompressed().data();
    SortedRun moved(std::move(run));
    REQUIRE(moved.decompressed().data() == data);
    REQUIRE(moved.decompressed() == std::vector<uint32_t>{1, 5, 9, 1000});
}

TEST_CASE("merge helper takes the footer without a copy", "[move]") {
    std::vector<uint64_t> offsets(1024, 16);
    const uint64_t *data = offsets.data();
    IndexMergeHelper helper(nullptr, 1, std::move(offsets));
    REQUIRE(helper.run_offset_cache.data() == data);
}
