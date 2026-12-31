# Keep JNI entrypoints and callback interfaces called from crates/surge-android.
-keep class dev.surge.app.Native { *; }
-keep interface dev.surge.app.SurgeListener { *; }
-keep interface dev.surge.app.InputListener { *; }
