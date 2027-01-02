# UniFFI / JNA native bridge: everything is reached reflectively or via JNI.
-keep class uniffi.** { *; }
-keep class com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure { *; }
-keepclassmembers class * extends com.sun.jna.Callback { *; }
-keep class com.aerodrop.app.** { *; }
-keep class zxingcpp.** { *; }
-dontwarn java.awt.**
-dontwarn javax.swing.**
-dontwarn org.slf4j.**
