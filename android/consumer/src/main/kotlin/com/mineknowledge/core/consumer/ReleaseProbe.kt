package com.mineknowledge.core.consumer

import android.app.Activity
import android.app.Instrumentation
import android.os.Bundle
import uniffi.mkcore.coreVersion

class ReleaseProbe : Instrumentation() {
    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        start()
    }

    override fun onStart() {
        val version = coreVersion()
        finish(Activity.RESULT_OK, Bundle().apply { putString("coreVersion", version) })
    }
}
