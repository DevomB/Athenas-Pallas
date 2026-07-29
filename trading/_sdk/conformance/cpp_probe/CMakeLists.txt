cmake_minimum_required(VERSION 3.16)
project(protocol_probe LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

add_executable(cpp_probe main.cpp)
set(PALLAS_CPP_SDK "${CMAKE_CURRENT_SOURCE_DIR}/../../cpp" CACHE PATH "Pallas C++ SDK")
target_include_directories(cpp_probe PRIVATE "${PALLAS_CPP_SDK}")

if(MSVC)
  target_compile_options(cpp_probe PRIVATE /W4)
else()
  target_compile_options(cpp_probe PRIVATE -Wall -Wextra -Wpedantic)
endif()
