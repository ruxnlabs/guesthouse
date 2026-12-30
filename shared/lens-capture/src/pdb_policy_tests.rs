use crate::*;

#[test]
fn pdb_policy_accepts_only_strict_local_windows_drive_paths() {
    assert_eq!(MAX_PDB_PATHS, 8);
    assert_eq!(MAX_PDB_PATH_LEN, 512);
    assert_eq!(validate_pdb_path(r"C:\game\pdb").unwrap(), r"C:\game\pdb");
    assert_eq!(validate_pdb_path(r"d:\builds\sym\").unwrap(), r"D:\builds\sym");
    assert_eq!(validate_pdb_path(r"E:\My Game\v1.2\pdb").unwrap(), r"E:\My Game\v1.2\pdb");
    assert_eq!(validate_pdb_path(r"C:\game\build\pdb\game.pdb").unwrap(), r"C:\game\build\pdb\game.pdb");

    for rejected in [
        "",
        r"C:\",
        r"C:relative\pdb",
        r"srv*C:\sym*https://msdl.microsoft.com/download/symbols",
        r"symsrv*symsrv.dll*C:\sym",
        "https://example.com/symbols",
        "http://127.0.0.1/pdb",
        "file:///C:/game/pdb",
        r"\\server\share\pdb",
        r"\\?\C:\game\pdb",
        r"\\.\pipe\foo",
        "C:/game/pdb",
        r"C:\game\..\secret",
        r"C:\game\.\pdb",
        r"C:\game\pdb;C:\other",
        r"C:\game\*.pdb",
        r"C:\game\pdb?",
        r"C:\game\pdb:stream",
        r"C:\game\\pdb",
        "C:\\game\\\0pdb",
        "C:\\game\\\npdb",
        "C:\\game\\pdb ",
        "C:\\game\\pdb.",
        r"%SystemRoot%\symbols",
        r"C:\%SystemRoot%\pdb",
        r"C:\game\[dir]\pdb",
        r"C:\game\dir]",
        "/usr/share/pdb",
    ] {
        assert!(validate_pdb_path(rejected).is_err(), "should reject {rejected:?}");
    }
    let too_long = format!(r"C:\{}", "a".repeat(MAX_PDB_PATH_LEN));
    assert!(matches!(validate_pdb_path(&too_long), Err(PdbPolicyError::TooLong { .. })));
    let too_many: Vec<String> = (0..=MAX_PDB_PATHS).map(|i| format!(r"C:\pdb\{i}")).collect();
    assert!(matches!(validate_pdb_paths(&too_many), Err(PdbPolicyError::TooManyPaths { .. })));
}
