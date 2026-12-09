# Tauri finds the Keystore plugin and its argument class by reflection, so
# the optimiser must not rename or remove them.
-keep class io.github.benmprojects.owndesk.KeystorePlugin { *; }
-keep class io.github.benmprojects.owndesk.KeystoreData { *; }

# The camera QR scanner (ML Kit) loads its parts by reflection too; without
# these the release build logs "Could not instantiate ...BarcodeRegistrar".
-keep class com.google.mlkit.** { *; }
-keep class * implements com.google.firebase.components.ComponentRegistrar { <init>(); }
-keep class com.google.android.gms.internal.mlkit_vision_barcode** { *; }
-dontwarn com.google.mlkit.**
