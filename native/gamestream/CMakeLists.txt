cmake_minimum_required(VERSION 3.24)
project(serein_moonlight LANGUAGES C)
set(CMAKE_C_STANDARD 11)
include(FetchContent)
set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)
FetchContent_Declare(moonlight
  GIT_REPOSITORY https://github.com/moonlight-stream/moonlight-common-c.git
  GIT_TAG b618ef257573b49d779ed8bf47ff1f46deca7154
  GIT_SUBMODULES_RECURSE TRUE)
FetchContent_MakeAvailable(moonlight)
FetchContent_Declare(embedded
  GIT_REPOSITORY https://github.com/moonlight-stream/moonlight-embedded.git
  GIT_TAG 33142e58ebd576085a076f4ce24881d20b3c4ef5
  GIT_SUBMODULES "")
FetchContent_GetProperties(embedded)
if(NOT embedded_POPULATED)
  FetchContent_Populate(embedded)
endif()
find_package(Python3 REQUIRED COMPONENTS Interpreter)
execute_process(COMMAND ${Python3_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/prepare.py
  ${embedded_SOURCE_DIR} ${CMAKE_CURRENT_BINARY_DIR}/gamestream
  COMMAND_ERROR_IS_FATAL ANY)
find_package(PkgConfig REQUIRED)
pkg_check_modules(MEDIA REQUIRED IMPORTED_TARGET libavcodec libavutil libswscale opus uuid libcurl expat)
find_package(OpenSSL REQUIRED)
find_package(Threads REQUIRED)
add_executable(serein-moonlight main.c
  ${CMAKE_CURRENT_BINARY_DIR}/gamestream/client.c
  ${CMAKE_CURRENT_BINARY_DIR}/gamestream/http.c
  ${CMAKE_CURRENT_BINARY_DIR}/gamestream/mkcert.c
  ${CMAKE_CURRENT_BINARY_DIR}/gamestream/xml.c)
target_include_directories(serein-moonlight PRIVATE ${CMAKE_CURRENT_BINARY_DIR}/gamestream ${CMAKE_CURRENT_SOURCE_DIR})
target_link_libraries(serein-moonlight PRIVATE moonlight-common-c PkgConfig::MEDIA OpenSSL::SSL OpenSSL::Crypto Threads::Threads)
target_compile_definitions(serein-moonlight PRIVATE _GNU_SOURCE)
target_compile_options(serein-moonlight PRIVATE -Wall -Wextra -Wno-deprecated-declarations)
install(TARGETS serein-moonlight RUNTIME DESTINATION libexec)
install(FILES COPYING DESTINATION share/licenses/serein-moonlight)

enable_testing()
add_executable(pairing-bounds-test bounds_test.c)
target_compile_definitions(pairing-bounds-test PRIVATE _GNU_SOURCE)
add_test(NAME pairing-bounds COMMAND pairing-bounds-test)
