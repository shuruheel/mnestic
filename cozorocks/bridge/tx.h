// Copyright 2022, The Cozo Project Authors.
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file,
// You can obtain one at https://mozilla.org/MPL/2.0/.

#ifndef COZOROCKS_TX_H
#define COZOROCKS_TX_H

#include <atomic>
#include "common.h"
#include "rocksdb/utilities/write_batch_with_index.h"
#include "slice.h"
#include "status.h"
#include "iter.h"

// Single-instance counters. Read before Commit clears the indexed batch.
// Include failed commit attempts and omit reads, explicit rollbacks, raw puts
// and bulk import, which have different durability contracts.
struct TransactionObservations {
    std::atomic<uint64_t> attempts{0};
    std::atomic<uint64_t> failures{0};
    std::atomic<uint64_t> bytes{0};
    std::atomic<uint64_t> max_bytes{0};
    std::atomic<uint64_t> max_keys{0};

    static void update_max(std::atomic<uint64_t> &high, uint64_t value) {
        auto previous = high.load(std::memory_order_relaxed);
        while (value > previous &&
               !high.compare_exchange_weak(previous, value, std::memory_order_relaxed)) {}
    }
};

struct TxBridge {
    shared_ptr<TransactionObservations> observations;
    OptimisticTransactionDB *odb;
    TransactionDB *tdb;
    unique_ptr<Transaction> tx;
    unique_ptr<WriteOptions> w_opts;
    unique_ptr<ReadOptions> r_opts;
    unique_ptr<OptimisticTransactionOptions> o_tx_opts;
    unique_ptr<TransactionOptions> p_tx_opts;
    ColumnFamilyHandle * cf_handle;
    // multi_get scratch (mnestic fork): results stay pinned here between
    // `multi_get` and the per-index `multi_get_val` reads, so values cross the
    // FFI zero-copy, as in SnapshotReadBridge. The Rust wrapper serialises
    // multi_get calls on one transaction.
    mutable std::vector<PinnableSlice> mg_vals;
    mutable std::vector<Status> mg_statuses;

    explicit TxBridge(TransactionDB *tdb_, ColumnFamilyHandle * cf_handle_) :
            odb(nullptr),
            tdb(tdb_),
            tx(),
            w_opts(new WriteOptions),
            r_opts(new ReadOptions),
            o_tx_opts(nullptr),
            p_tx_opts(new TransactionOptions),
            cf_handle(cf_handle_) {
        r_opts->ignore_range_deletions = true;
    }

    inline WriteOptions &get_w_opts() {
        return *w_opts;
    }

//    inline ReadOptions &get_r_opts() {
//        return *r_opts;
//    }

    inline void verify_checksums(bool val) {
        r_opts->verify_checksums = val;
    }

    inline void fill_cache(bool val) {
        r_opts->fill_cache = val;
    }

    inline unique_ptr<IterBridge> iterator() const {
        return make_unique<IterBridge>(&*tx);
    };

    inline void set_snapshot(bool val) {
        if (tx != nullptr) {
            if (val) {
                tx->SetSnapshot();
            }
        } else if (o_tx_opts != nullptr) {
            o_tx_opts->set_snapshot = val;
        } else if (p_tx_opts != nullptr) {
            p_tx_opts->set_snapshot = val;
        }
    }

    inline void clear_snapshot() {
        tx->ClearSnapshot();
    }

    [[nodiscard]] inline DB *get_db() const {
        if (tdb != nullptr) {
            return tdb;
        } else {
            return odb;
        }
    }

    void start();

    inline unique_ptr<PinnableSlice> get(RustBytes key, bool for_update, RocksDbStatus &status) const {
        Slice key_ = convert_slice(key);
        auto ret = make_unique<PinnableSlice>();
        if (for_update) {
            auto s = tx->GetForUpdate(*r_opts, cf_handle, key_, &*ret);
            write_status(s, status);
        } else {
            auto s = tx->Get(*r_opts, key_, &*ret);
            write_status(s, status);
        }
        return ret;
    }

    inline void exists(RustBytes key, bool for_update, RocksDbStatus &status) const {
        Slice key_ = convert_slice(key);
        auto ret = PinnableSlice();
        if (for_update) {
            auto s = tx->GetForUpdate(*r_opts, cf_handle, key_, &ret);
            write_status(s, status);
        } else {
            auto s = tx->Get(*r_opts, key_, &ret);
            write_status(s, status);
        }
    }

    // Batched non-locking read through the transaction (mnestic fork).
    // Transaction::MultiGet reads the transaction's own write batch and then
    // the DB (WriteBatchWithIndex::MultiGetFromBatchAndDB), with the same
    // ReadOptions and column family as a non-locking `get`, so it returns what
    // a loop of `get(key, false)` returns, with one batched DB lookup for the
    // keys the batch does not settle. There is deliberately no locking
    // variant: RocksDB's MultiGetForUpdate is itself a loop of locking gets.
    // Keys arrive concatenated (`keys_concat`) with per-key lengths
    // (`key_lens`); values are read back per index via `multi_get_val`.
    inline void multi_get(RustBytes keys_concat, rust::Slice<const ::std::uint64_t> key_lens,
                          RocksDbStatus &status) const {
        const size_t n = key_lens.size();
        std::vector<Slice> keys;
        keys.reserve(n);
        const char *base = reinterpret_cast<const char *>(keys_concat.data());
        size_t off = 0;
        for (size_t i = 0; i < n; ++i) {
            keys.emplace_back(base + off, key_lens[i]);
            off += key_lens[i];
        }
        mg_vals = std::vector<PinnableSlice>(n);
        mg_statuses = std::vector<Status>(n);
        tx->MultiGet(*r_opts, get_db()->DefaultColumnFamily(), n, keys.data(), mg_vals.data(),
                     mg_statuses.data());
        write_status(Status::OK(), status);
    }

    inline RustBytes multi_get_val(::std::uint64_t i, RocksDbStatus &status) const {
        write_status(mg_statuses[i], status);
        return convert_pinnable_slice_back(mg_vals[i]);
    }

    // Releases the last batch's values and pinned block-cache handles once the
    // caller has copied them, instead of holding them until the next batch or
    // the end of the transaction.
    inline void multi_get_clear() const {
        mg_vals.clear();
        mg_statuses.clear();
    }

    inline void put(RustBytes key, RustBytes val, RocksDbStatus &status) const {
        write_status(tx->Put(convert_slice(key), convert_slice(val)), status);
    }

    inline void del(RustBytes key, RocksDbStatus &status) const {
        write_status(tx->Delete(convert_slice(key)), status);
    }

    inline void commit(RocksDbStatus &status) {
        if (!observations) {
            write_status(tx->Commit(), status);
            return;
        }
        auto *batch = tx->GetWriteBatch()->GetWriteBatch();
        const bool writing = batch->Count() != 0;
        if (writing) {
            const auto bytes = batch->GetDataSize();
            observations->attempts.fetch_add(1, std::memory_order_relaxed);
            observations->bytes.fetch_add(bytes, std::memory_order_relaxed);
            TransactionObservations::update_max(observations->max_bytes, bytes);
            TransactionObservations::update_max(observations->max_keys, tx->GetNumKeys());
        }
        auto result = tx->Commit();
        if (writing && !result.ok()) {
            observations->failures.fetch_add(1, std::memory_order_relaxed);
        }
        write_status(result, status);
    }

    inline void rollback(RocksDbStatus &status) {
        write_status(tx->Rollback(), status);
    }

    inline void rollback_to_savepoint(RocksDbStatus &status) {
        write_status(tx->RollbackToSavePoint(), status);
    }

    inline void pop_savepoint(RocksDbStatus &status) {
        write_status(tx->PopSavePoint(), status);
    }

    inline void set_savepoint() {
        tx->SetSavePoint();
    }
};

#endif //COZOROCKS_TX_H
