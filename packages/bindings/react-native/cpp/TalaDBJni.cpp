/**
 * TalaDB JNI glue — Android only.
 *
 * Exposes `nativeInstall(jsContextNativePtr, dbPath, configJson)` to Kotlin so
 * that `TalaDBModule.kt` can install the JSI HostObject from the JS thread.
 *
 * The function signature must match the Kotlin `external fun` declaration:
 *   package  : com.taladb
 *   class    : TalaDBModule
 *   method   : nativeInstall(Long, String, String?)
 *
 * CMakeLists.txt compiles this file together with TalaDBHostObject.cpp.
 */

#include <jni.h>
#include <jsi/jsi.h>
#include <string>

#include "TalaDBHostObject.h"
#include "taladb.h"

using namespace facebook::jsi;

extern "C" JNIEXPORT jstring JNICALL
Java_com_taladb_TalaDBModule_nativeInstall(
        JNIEnv  *env,
        jobject  /* thiz */,
        jlong    jsContextNativePtr,
        jstring  dbPathJ,
        jstring  configJsonJ)
{
    // Close any previous database before reopening the same redb file. This is
    // lifecycle cleanup with nobody to report to: a failed final flush of the
    // previous database does not fail the new open.
    auto &rt = *reinterpret_cast<Runtime *>(jsContextNativePtr);
    (void)taladb::TalaDBHostObject::uninstall(rt);

    // Resolve db path
    const char *dbPathC = env->GetStringUTFChars(dbPathJ, nullptr);
    std::string dbPath(dbPathC);
    env->ReleaseStringUTFChars(dbPathJ, dbPathC);

    // Open the Rust database — use taladb_open_with_config when config provided
    TalaDbHandle *db = nullptr;
    if (configJsonJ != nullptr) {
        const char *configC = env->GetStringUTFChars(configJsonJ, nullptr);
        db = taladb_open_with_config(dbPath.c_str(), configC);
        env->ReleaseStringUTFChars(configJsonJ, configC);
    } else {
        db = taladb_open(dbPath.c_str());
    }
    if (!db) {
        const char *error = taladb_last_error();
        return env->NewStringUTF(error ? error : "failed to open TalaDB");
    }

    // Install the JSI HostObject as global.__TalaDB__
    taladb::TalaDBHostObject::install(rt, db);
    return nullptr;
}

// Returns null on success, otherwise the close error (a failed final flush
// under eventual durability; the database is closed regardless). The JNI
// symbol does not encode the return type; Kotlin declares `String?`.
extern "C" JNIEXPORT jstring JNICALL
Java_com_taladb_TalaDBModule_nativeClose(JNIEnv *env, jobject, jlong jsContextNativePtr) {
    auto &rt = *reinterpret_cast<Runtime *>(jsContextNativePtr);
    std::string error = taladb::TalaDBHostObject::uninstall(rt);
    if (error.empty()) {
        return nullptr;
    }
    return env->NewStringUTF(error.c_str());
}

// Install `global.__TalaDBTools__`, the handle-less backup entry (v0.14.0
// M4-B). Opens no database. Kotlin: nativeInstallTools(Long, String, String): String?
// (null on success, else the error).
extern "C" JNIEXPORT jstring JNICALL
Java_com_taladb_TalaDBModule_nativeInstallTools(
        JNIEnv  *env,
        jobject  /* thiz */,
        jlong    jsContextNativePtr,
        jstring  databaseDirectoryJ,
        jstring  backupDirectoryJ)
{
    auto &rt = *reinterpret_cast<Runtime *>(jsContextNativePtr);
    auto utf8 = [env](jstring s) {
        const char *c = env->GetStringUTFChars(s, nullptr);
        std::string out(c ? c : "");
        if (c) env->ReleaseStringUTFChars(s, c);
        return out;
    };
    // A C++ exception must not cross JNI (it aborts the process): return it.
    try {
        // Android keeps databases in noBackupFilesDir, which is never backed
        // up, so restores need no per-file exclusion.
        taladb::TalaDBToolsHostObject::install(rt, utf8(databaseDirectoryJ), utf8(backupDirectoryJ),
                                               /*excludeRestoredFromBackup=*/false);
        return nullptr;
    } catch (const std::exception &e) {
        return env->NewStringUTF(e.what());
    } catch (...) {
        return env->NewStringUTF("failed to install the TalaDB backup entry");
    }
}
