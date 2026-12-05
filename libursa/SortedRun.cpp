#include "SortedRun.h"

#include <algorithm>
#include <cstring>
#include <limits>
#include <stdexcept>

#include "Utils.h"

void SortedRun::validate_compression(bool expected) {
    if (!empty() && is_compressed() != expected) {
        throw std::runtime_error("Run was in invalid compression state");
    }
}

std::vector<uint32_t>::iterator SortedRun::begin() {
    validate_compression(false);
    return sequence_.begin();
}

std::vector<uint32_t>::iterator SortedRun::end() {
    validate_compression(false);
    return sequence_.end();
}

void SortedRun::do_or(SortedRun &other) {
    // In almost every case this is already decompressed.
    decompress();
    other.decompress();
    std::vector<FileId> new_results;
    std::set_union(other.begin(), other.end(), begin(), end(),
                   std::back_inserter(new_results));
    std::swap(new_results, sequence_);
}

// Read VLE integer under run_it_ and do the intersection.
void IntersectionHelper::step_single() {
    const uint8_t *after = run_it_;
    uint64_t next = next_run_id(next_min_, read_vle(&after, run_end_));
    if (next < *seq_it_) {
        next_min_ = next + 1;
        run_it_ = after;
        return;
    }
    if (*seq_it_ == next) {
        *seq_out_++ = *seq_it_;
        next_min_ = next + 1;
        run_it_ = after;
    }
    seq_it_++;
}

// Read 8 bytes under run_it_. If all are small, intersect them all.
// Returns true if the method can continue, and false if the batch has to go
// through the slow path (a large int, or ids too close to the FileId limit).
bool IntersectionHelper::step_by_8() {
    constexpr int BATCH_SIZE = 8;
    constexpr uint64_t VLE_MASK = 0x8080808080808080UL;

    // The run has no alignment, so load the bytes with memcpy.
    uint64_t qword;
    std::memcpy(&qword, run_it_, sizeof(qword));
    if ((qword & VLE_MASK) != 0) {
        // A large byte (>0x80) was found, handle them in a slow path.
        return false;
    }

    // Every byte is a whole number here, the delta minus one, so the last
    // element of the batch is next_min_ + 7 + sum of the bytes.
    // Sum the bytes in the register: pairs into 16-bit lanes (each at most
    // 254), then all four lanes with one multiply (at most 1016).
    constexpr uint64_t EVEN_BYTES = 0x00FF00FF00FF00FFUL;
    constexpr uint64_t LANES = 0x0001000100010001UL;
    const uint64_t pairs = (qword & EVEN_BYTES) + ((qword >> 8U) & EVEN_BYTES);
    const uint64_t byte_sum = (pairs * LANES) >> 48U;
    uint64_t last_in_batch = next_min_ + BATCH_SIZE - 1 + byte_sum;

    // Fast-fast path. Maybe we can just add all 8 bytes and still are
    // below the next sequence byte (i.e. nothing to do in intersection).
    // That also keeps every id of the batch within the FileId range.
    if (last_in_batch < *seq_it_) {
        run_it_ += BATCH_SIZE;
        next_min_ = last_in_batch + 1;
        return true;
    }

    if (last_in_batch > std::numeric_limits<FileId>::max()) {
        // Let step_single check every element against the limit.
        return false;
    }

    // Regular batch: like step_single but we know are only dealing with bytes.
    for (const uint8_t *end = run_it_ + BATCH_SIZE;
         run_it_ < end && seq_it_ < seq_end_;) {
        uint64_t next = next_min_ + *run_it_;
        if (next < *seq_it_) {
            next_min_ = next + 1;
            run_it_ += 1;
            continue;
        }
        if (*seq_it_ == next) {
            *seq_out_++ = *seq_it_;
            next_min_ = next + 1;
            run_it_ += 1;
        }
        seq_it_++;
    }
    return true;
}

// Do the intersection in batches of 8 bytes at once.
void IntersectionHelper::intersect_by_8() {
    // Compare lengths rather than run_end_ - 8, which points before the
    // start of a short run.
    while (run_end_ - run_it_ > 8 && seq_it_ < seq_end_) {
        if (step_by_8()) {
            continue;
        }
        step_single();
    }
}

// This function is basically std::set_intersection, but optimized as
// much as possible (since sometimes almost 50% of time is spent here).
void IntersectionHelper::intersect() {
    intersect_by_8();
    while (run_it_ < run_end_ && seq_it_ < seq_end_) {
        step_single();
    }
}

void SortedRun::do_and(SortedRun &other) {
    decompress();
    std::vector<uint32_t>::iterator new_end;
    if (other.is_compressed()) {
        IntersectionHelper helper(&sequence_, &other.run_);
        helper.intersect();
        new_end = begin() + helper.result_size();
    } else {
        new_end = std::set_intersection(other.begin(), other.end(), begin(),
                                        end(), begin());
    }
    sequence_.erase(new_end, end());
}

void SortedRun::decompress() {
    if (run_.empty()) {
        // Already decompressed
        return;
    }

    sequence_ = read_compressed_run(run_.data(), run_.data() + run_.size());
    std::vector<uint8_t> empty;
    run_.swap(empty);
}

SortedRun SortedRun::pick_common(int cutoff,
                                 std::vector<SortedRun *> &sources) {
    // returns all FileIds which appear at least `cutoff` times among provided
    // `sources`
    using FileIdRange = std::pair<std::vector<FileId>::const_iterator,
                                  std::vector<FileId>::const_iterator>;
    std::vector<FileId> result;
    std::vector<FileIdRange> heads;
    heads.reserve(sources.size());

    for (auto source : sources) {
        source->decompress();
        if (!source->empty()) {
            heads.emplace_back(std::make_pair(source->begin(), source->end()));
        }
    }

    while (static_cast<int>(heads.size()) >= cutoff) {
        // pick lowest possible FileId value among all current heads
        int min_index = 0;
        FileId min_id = *heads[0].first;
        for (int i = 1; i < static_cast<int>(heads.size()); i++) {
            if (*heads[i].first < min_id) {
                min_index = i;
                min_id = *heads[i].first;
            }
        }

        // fix on that particular value selected in previous step and count
        // number of repetitions among heads.
        // Note that it's implementation-defined that std::vector<FileId>
        // is always sorted and we use this fact here.
        int repeat_count = 0;
        for (int i = min_index; i < static_cast<int>(heads.size()); i++) {
            if (*heads[i].first == min_id) {
                repeat_count += 1;
                heads[i].first++;
                // head ended, we may get rid of it
                if (heads[i].first == heads[i].second) {
                    heads.erase(heads.begin() + i);
                    i--;  // Be careful not to skip elements!
                }
            }
        }

        // this value has enough repetitions among different heads to add it to
        // the result set
        if (repeat_count >= cutoff) {
            result.push_back(min_id);
        }
    }

    return SortedRun(std::move(result));
}

const std::vector<uint32_t> &SortedRun::decompressed() {
    decompress();
    return sequence_;
}
