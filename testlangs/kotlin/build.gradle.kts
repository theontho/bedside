import java.io.OutputStream
// vitals-kt / vitals-ktjvm: Kotlin Multiplatform port of vitals.
// Kotlin stdlib + platform.posix/cinterop (native) + java.base/FFM (JVM) only.
plugins {
    kotlin("multiplatform") version "2.5.0"
}

kotlin {
    jvmToolchain(27)
    jvm {
        compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_27) }
    }
    listOf(macosArm64(), linuxX64(), linuxArm64()).forEach { t ->
        t.compilations.getByName("main").cinterops.create("vsys") {
            definitionFile.set(project.file(if (t.name.startsWith("macos")) "src/cinterop/vsys_macos.def" else "src/cinterop/vsys_linux.def"))
            includeDirs(project.file("src/cinterop"))
        }
        t.binaries.executable {
            baseName = "vitals-kt"
            entryPoint = "vitals.main"
        }
    }
    mingwX64().apply {
        compilations.getByName("main").cinterops.create("vsys_win") {
            definitionFile.set(project.file("src/cinterop/vsys_win.def"))
            includeDirs(project.file("src/cinterop"))
        }
        binaries.executable {
            baseName = "vitals-kt"
            entryPoint = "vitals.main"
        }
    }
    applyDefaultHierarchyTemplate()
    sourceSets {
        val commonMain by getting { kotlin.srcDir("src/common") }
        val commonTest by getting {
            kotlin.srcDir("tests")
            dependencies { implementation(kotlin("test")) }
        }
        val nativeMain by getting
        val posixMain by creating {
            dependsOn(nativeMain)
            kotlin.srcDir("src/native")
        }
        val macosMain by getting {
            dependsOn(posixMain)
            kotlin.srcDir("src/macos")
        }
        val linuxMain by getting {
            dependsOn(posixMain)
            kotlin.srcDir("src/linux")
        }
        val mingwMain by getting { kotlin.srcDir("src/mingw") }
        val jvmMain by getting { kotlin.srcDir("src/jvm") }
        all {
            languageSettings.optIn("kotlinx.cinterop.ExperimentalForeignApi")
            languageSettings.optIn("kotlin.experimental.ExperimentalNativeApi")
            languageSettings.optIn("kotlinx.cinterop.BetaInteropApi")
        }
    }
}

// The JVM launcher: a plain jar (stdlib bundled) run by bin/vitals-ktjvm.
val ktjvmJar by tasks.registering(Jar::class) {
    archiveFileName.set("vitals-ktjvm.jar")
    destinationDirectory.set(layout.buildDirectory.dir("ktjvm"))
    manifest { attributes("Main-Class" to "vitals.JvmMainKt", "Enable-Native-Access" to "ALL-UNNAMED") }
    val main = kotlin.jvm().compilations.getByName("main")
    from(main.output.allOutputs)
    dependsOn(main.compileTaskProvider)
    from({ main.runtimeDependencyFiles!!.filter { it.name.endsWith(".jar") }.map { zipTree(it) } })
    duplicatesStrategy = DuplicatesStrategy.EXCLUDE
    exclude("META-INF/*.kotlin_module", "META-INF/versions/**")
}

// AOT cache (JDK 25+, JEP 483/515) for bin/vitals-ktjvm: classes loaded and
// linked plus method profiles from a training run with the launcher's flags
// (keep JVM_FLAGS equal to the launcher's; a cache made with other flags is
// ignored). The training run is a TUI dump without a daemon (local sampling,
// every box) in a scratch directory.
val JVM_FLAGS = listOf(
    "-XX:+UseSerialGC", "-Xss512k", "-XX:TieredStopAtLevel=1", "-XX:CICompilerCount=1", "-XX:-UsePerfData",
    "-Xmx256m", "-XX:MaxMetaspaceSize=64m", "-XX:ReservedCodeCacheSize=16m",
)
val ktjvmAot by tasks.registering(Exec::class) {
    dependsOn(ktjvmJar)
    val jar = layout.buildDirectory.file("ktjvm/vitals-ktjvm.jar")
    val aot = layout.buildDirectory.file("ktjvm/vitals-ktjvm.aot")
    val tmp = layout.buildDirectory.dir("ktjvm/aot-train")
    val launcher = javaToolchains.launcherFor { languageVersion.set(JavaLanguageVersion.of(27)) }
    inputs.file(jar)
    outputs.file(aot)
        doFirst {
        aot.get().asFile.delete()
        tmp.get().asFile.deleteRecursively()
        tmp.get().asFile.mkdirs()
        val t = tmp.get().asFile.absolutePath
        commandLine(
            listOf(launcher.get().executablePath.asFile.absolutePath) + JVM_FLAGS + listOf(
                "-XX:AOTCacheOutput=" + aot.get().asFile.absolutePath, "-Xlog:aot=off", "-Xlog:cds=off",
                "--enable-native-access=ALL-UNNAMED", "-jar", jar.get().asFile.absolutePath,
                "--dump", "120x40", "--data", "$t/d", "--socket", "$t/s",
            ),
        )
        environment("XDG_CONFIG_HOME", t)
        standardOutput = OutputStream.nullOutputStream()
    }
    doLast { tmp.get().asFile.deleteRecursively() }
}

tasks.withType<Test>().configureEach { jvmArgs("--enable-native-access=ALL-UNNAMED") }
