# ==============================================================================
# WING PhotoVault ブラインドテスト環境パス定義 (test-env.psd1)
# ==============================================================================
# 【使い方】
#   1. 下の 6 箇所に、このマシンで用意したドライブや SMB 共有パスを記入して保存します。
#      （空文字 "" のままにした項目は、自動的にこのフォルダ配下のローカルフォルダを使います）
#   2. 保存後、このフォルダで以下を実行してください:
#
#        powershell -ExecutionPolicy Bypass -File .\tools\blind-test-init.ps1
#
#      -> corpus/ の写真が各ドライブへ自動振り分けされ、
#         codex-workspace\BLIND_TEST_MISSION.md のパス欄記入と
#         テスト前スナップショット取得まで一括で完了します。
# ==============================================================================
@{
    # 擬似 SD カード（M02 の import 元: corpus\2026\* がコピーされます）
    # 例: "D:\" または "D:\mock-card"（空文字なら codex-workspace\mock-card を使用）
    MockCardRoot       = "D:\"

    # 1) ssd_hot (tier=hot, managed) - 初期は空（M02 で MockCardRoot から取り込みます）
    HotRoot            = "E:\"

    # 2) ssd_warm (tier=warm, managed) - corpus\2025\* (RAW + JPG + Enhanced DNG) が配置されます
    WarmRoot           = "F:\"

    # 3) hdd_archive (tier=archive, managed) - corpus\2024\*, 2020\*, 2011\* が配置されます（M10 切断対象）
    ArchiveRoot        = "G:\"

    # 4) nas_backup (tier=backup, managed) - 初期は空（M05 の backup 先）
    # 例: "\\192.168.1.50\photo_backup" または "\\vm-nas1\photo_backup"
    BackupManagedRoot  = ""

    # 5) nas_ext_ro (tier=backup, read_only / external) - corpus\2011\* が配置されます
    # ※ SMB 側を既に読取専用にロック済みの場合は、サーバー側で先に corpus\2011 を置いておいてください
    # 例: "\\192.168.1.51\photo_ext" または "\\vm-nas2\photo_ext"
    BackupExternalRoot = ""

    # Codex 専用ワークスペース出力先（空文字なら .\codex-workspace を使用）
    WorkspaceDir       = ""
}
