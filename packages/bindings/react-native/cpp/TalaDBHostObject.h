#pragma once

#include <jsi/jsi.h>
#include <memory>
#include <mutex>
#include <string>
#include <vector>
#include "taladb.h"

namespace taladb {

class TalaDBToolsHostObject;

/**
 * TalaDBHostObject — JSI HostObject wrapping the Rust taladb-ffi C library.
 *
 * Installed into the JS runtime as a global:
 *   global.__TalaDB__ = <TalaDBHostObject instance>
 *
 * Every property access returns a JSI Function. `callAsync` and vector search
 * run Rust work on a bounded background executor and resolve a Promise from a
 * short JS timer; legacy synchronous methods remain for binary compatibility.
 *
 * JSON is used at the C boundary:
 *   JS object  →  JSON.stringify  →  C string  →  Rust  →  C string  →  JSON.parse  →  JS object
 *
 * Lifetime: every function `get` returns holds a shared_ptr to this object, so
 * JS can keep `const find = __TalaDB__.find` after `__TalaDB__` itself has been
 * collected without the function pointing at a destroyed object. The database
 * closes when the last of them is collected, or on an explicit `close()`.
 * Must be owned by a shared_ptr (see `install`).
 */
class TalaDBHostObject : public facebook::jsi::HostObject,
                         public std::enable_shared_from_this<TalaDBHostObject> {
public:
    explicit TalaDBHostObject(TalaDbHandle *db);
    ~TalaDBHostObject() override;

    facebook::jsi::Value get(facebook::jsi::Runtime &rt,
                             const facebook::jsi::PropNameID &name) override;

    void set(facebook::jsi::Runtime &rt,
             const facebook::jsi::PropNameID &name,
             const facebook::jsi::Value &value) override;

    std::vector<facebook::jsi::PropNameID>
    getPropertyNames(facebook::jsi::Runtime &rt) override;

    /** Install this object as global.__TalaDB__ in the given runtime. */
    static void install(facebook::jsi::Runtime &rt, TalaDbHandle *db);

    /**
     * Close the database installed as global.__TalaDB__, if any, and clear the
     * global. Clearing the global alone only closes the database when the JS
     * garbage collector next frees the HostObject, so the file stays locked and
     * an immediate reopen of the same path fails.
     *
     * Never throws. Returns an empty string on success, otherwise the error
     * `close` reported — for this module, a failed final flush under eventual
     * durability, after which the database is closed regardless. An explicit
     * application close turns it into a rejection; a teardown that has nobody
     * to report to may ignore it.
     */
    static std::string uninstall(facebook::jsi::Runtime &rt);

private:
    // Shares the JSON helpers below.
    friend class TalaDBToolsHostObject;

    TalaDbHandle *db_;

    // Close the handle once and clear it. Returns the FFI error message
    // (empty on success), read on the calling thread right after
    // `taladb_close`. A closed object returns an empty string.
    std::string closeHandle();

    // JSON helpers
    static std::string stringify(facebook::jsi::Runtime &rt,
                                 const facebook::jsi::Value &val);
    static facebook::jsi::Value parse(facebook::jsi::Runtime &rt,
                                      const std::string &json);

    // Convenience: convert a nullable JSI Value to a JSON C-string.
    // Returns "{}" when the value is null/undefined.
    static std::string valueToFilterJson(facebook::jsi::Runtime &rt,
                                         const facebook::jsi::Value &val);

    // ------------------------------------------------------------------
    // Float32Array helpers — zero-copy extraction from JSI
    // ------------------------------------------------------------------
    //
    // Accepts a JS `Float32Array` *or* a plain `number[]`. Populates `out`
    // with a copy of the values (kept alive by the caller for the FFI call).
    // Throws JSError when the value is neither.
    static void extractF32Query(facebook::jsi::Runtime &rt,
                                const facebook::jsi::Value &val,
                                std::vector<float> &out);

public:
    // Poll a TalaDbJob from the JS thread via a short setTimeout until done,
    // then resolve / reject a Promise with the result / error.
    static facebook::jsi::Value awaitJobAsPromise(facebook::jsi::Runtime &rt,
                                                  TalaDbJob *job,
                                                  bool parseAsJson);
};

/**
 * TalaDBToolsHostObject — the handle-less backup entry (v0.14.0 M4-B, ADR-010).
 *
 * Installed as `global.__TalaDBTools__` by `TalaDBModule.installBackupTools()`
 * (and by `initialize`), so a backup can be verified or restored before any
 * database is open, for example on a new device. It reaches only the FFI's
 * handle-less operations, through `taladb_call_start(NULL, …)` (long work, on
 * the job executor) and `taladb_call(NULL, …)` (status, cancel and artifact
 * removal: short, on the JS thread). Artifact bytes never cross JSI: every
 * operation takes file paths.
 *
 * It also carries the two app-private directories the native module chose:
 * `databaseDirectory` (where `initialize(name)` opens databases, and so where
 * a restore publishes) and `backupDirectory` (where backups are written).
 *
 * When the runtime goes away (reload, invalidation) the destructor cancels
 * every job this object started that is still running, so no restore keeps
 * working, or publishes, for a JS world that no longer exists.
 *
 * `excludeRestoredFromBackup` (iOS): every restore is asked to exclude its
 * files from iCloud and device backup from the moment they exist, the policy
 * `initialize` applies to every database (RB-M4B-06). It is set here, not by
 * JavaScript, and cannot be turned off from JavaScript.
 */
class TalaDBToolsHostObject : public facebook::jsi::HostObject,
                              public std::enable_shared_from_this<TalaDBToolsHostObject> {
public:
    TalaDBToolsHostObject(std::string databaseDirectory, std::string backupDirectory,
                          bool excludeRestoredFromBackup);
    ~TalaDBToolsHostObject() override;

    facebook::jsi::Value get(facebook::jsi::Runtime &rt,
                             const facebook::jsi::PropNameID &name) override;

    std::vector<facebook::jsi::PropNameID>
    getPropertyNames(facebook::jsi::Runtime &rt) override;

    /** Install as global.__TalaDBTools__ in the given runtime (replacing any). */
    static void install(facebook::jsi::Runtime &rt,
                        const std::string &databaseDirectory,
                        const std::string &backupDirectory,
                        bool excludeRestoredFromBackup);

private:
    std::string databaseDirectory_;
    std::string backupDirectory_;
    bool excludeRestoredFromBackup_;
    std::mutex jobsMutex_;
    std::vector<std::string> jobIds_;

    void remember(const std::string &jobId);
};

/** Overwrite a string that carried key material, then empty it. Best effort:
 *  copies the JS engine or the C++ library made earlier are out of reach. */
void wipe(std::string &s);

} // namespace taladb
