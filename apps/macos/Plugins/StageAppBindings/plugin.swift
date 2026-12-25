import PackagePlugin

/// Copies `rdx_app.swift`, the generated bindings of what the `rdx-app` crate itself exports,
/// from the repository's build output into the build directory as a source of `RDXCore`.
@main
struct StageAppBindings: BuildToolPlugin {
    func createBuildCommands(context: PluginContext, target: Target) throws -> [Command] {
        let repository = context.package.directory.removingLastComponent().removingLastComponent()
        let generated = repository.appending(subpath: "target/bindings/swift/rdx_app.swift")
        let staged = context.pluginWorkDirectory.appending("rdx_app.swift")
        return [
            .buildCommand(
                displayName: "Staging the app's generated bindings",
                executable: Path("/bin/cp"),
                arguments: [generated.string, staged.string],
                inputFiles: [generated],
                outputFiles: [staged]
            ),
        ]
    }
}
